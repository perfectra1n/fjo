//! Review requests: `pr create -r` and `pr edit --add-reviewer`, `--remove-reviewer`.
//!
//! A reviewer is a user (`@me` included) or a team, written `ORG/TEAM`. Forgejo keeps the two in
//! separate fields of one request, the teams by their bare names. On a repository that a user owns
//! it passes over the teams and answers with a success, and it looks a team up only once it has
//! asked the users, so the teams are checked before anything is written.

use forgejo_client::Api;
use forgejo_core::Result;
use forgejo_core::error::render::Command;
use forgejo_core::types::RepoSlug;
use forgejo_core::types::ids::IssueIndex;
use forgejo_model::{PullRequest, PullReviewRequestOptions, Team};

use crate::args::{Principal, UserArg, resolve_users};
use crate::cmd::issue::meta::{At, Rest};
use crate::cmd::protection::{TeamUse, check_teams_for};
use crate::cmd::support::resolve::{self, same_name_ci};
use crate::cmd::support::{Compare, SetEdit, usage};

/// Refuse a team that cannot review in `slug` (see the module docs). One whose organization does
/// not show this token its teams is left to Forgejo.
pub async fn check(api: &Api, slug: &RepoSlug, who: &[&Principal]) -> Result<()> {
    check_teams_for(api, slug, who, TeamUse::Review).await?;
    for p in who {
        let Principal::Team(team) = p else { continue };
        match resolve::team(api, &slug.owner, team.team()).await {
            Err(e) if matches!(e.ctx.status, Some(401 | 403)) => return Ok(()),
            other => other.map(drop)?,
        }
    }
    Ok(())
}

/// The reviewers of one request, with `@me` a login.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Reviewers {
    users: Vec<String>,
    /// Bare names: the organization is the repository's owner.
    teams: Vec<String>,
}

impl Reviewers {
    pub async fn resolve(api: &Api, who: &[Principal]) -> Result<Self> {
        let (users, teams) = Principal::split(who);
        let users: Vec<UserArg> = users.into_iter().cloned().collect();
        let teams = teams.iter().map(|t| t.team().to_owned()).collect();
        Ok(Self { users: resolve_users(api, &users).await?, teams })
    }

    pub fn is_empty(&self) -> bool {
        self.users.is_empty() && self.teams.is_empty()
    }

    /// Refuse someone who is asked and no longer asked at once: `@me` and a login can name one
    /// user.
    pub fn apart_from(&self, removed: &Self) -> Result<()> {
        for (add, remove) in [(&self.users, &removed.users), (&self.teams, &removed.teams)] {
            SetEdit::new(add, remove).validate("reviewer", Compare::IgnoreCase)?;
        }
        Ok(())
    }

    fn body(&self) -> PullReviewRequestOptions {
        let some = |names: &Vec<String>| (!names.is_empty()).then(|| names.clone());
        PullReviewRequestOptions { reviewers: some(&self.users), team_reviewers: some(&self.teams) }
    }

    /// Each as it is typed: `bob`, `acme/core`.
    pub fn names(&self, slug: &RepoSlug) -> Vec<String> {
        let teams = self.teams.iter().map(|t| format!("{}/{t}", slug.owner));
        self.users.iter().cloned().chain(teams).collect()
    }

    /// `cmd`, a `pr edit`, with the flags that ask for them.
    pub fn flags(&self, cmd: Command, slug: &RepoSlug) -> Command {
        self.names(slug).iter().fold(cmd, |cmd, name| cmd.flag_value("--add-reviewer", name))
    }

    /// Ask them to review pull request `index`, beside those who were asked before.
    pub async fn ask(&self, api: &Api, slug: &RepoSlug, index: IssueIndex) -> Result<()> {
        let (api, body) = (api.repo(), self.body());
        let sent = api.create_pull_review_requests(&slug.owner, &slug.name, index.get(), &body);
        sent.await.map(drop)
    }

    /// Ask them no longer.
    pub async fn withdraw(&self, api: &Api, slug: &RepoSlug, index: IssueIndex) -> Result<()> {
        let api = api.repo();
        api.delete_pull_review_requests(&slug.owner, &slug.name, index.get(), &self.body()).await
    }

    /// Those of them `pr` is waiting for (`asked`), or is not. An account named by its email
    /// address, which Forgejo takes, is in neither: `pr` has its login.
    pub fn that_are(&self, asked: bool, pr: &PullRequest, slug: &RepoSlug) -> Vec<String> {
        let users =
            self.users.iter().filter(|u| !u.contains('@')).filter(|u| {
                pr.requested_reviewers.iter().any(|r| same_name_ci(&r.login, u)) == asked
            });
        let teams = self.teams.iter().filter(|t| {
            pr.requested_reviewers_teams.iter().any(|r| same_name_ci(&r.name, t)) == asked
        });
        users.cloned().chain(teams.map(|t| format!("{}/{t}", slug.owner))).collect()
    }
}

/// Request the reviews of `ask` and take back those of `withdraw`, with each in `rest`, and answer
/// `pr` as it then is. Forgejo passes over some requests with a success, so it is read again,
/// as `view` does.
pub async fn write(
    at: At<'_>,
    pr: PullRequest,
    (ask, withdraw): (&Reviewers, &Reviewers),
    view: Command,
    rest: &mut Rest,
) -> Result<PullRequest> {
    let At { api, slug, .. } = at;
    let number = pr.number;
    let asked = |who: &[String]| format!("a review of #{number} was asked of {}", who.join(", "));
    let withdrawn = |who: &[String]| {
        format!("the request for a review of #{number} by {} was withdrawn", who.join(", "))
    };
    let mut sent = false;
    if !ask.is_empty() {
        let names = ask.names(slug);
        match ask.ask(api, slug, number).await {
            Ok(()) => {
                rest.done(asked(&names));
                sent = true;
            }
            Err(e) => rest.failed(format!("ask {} to review", names.join(", ")), e, |cmd| {
                ask.flags(cmd, slug)
            })?,
        }
    }
    if !withdraw.is_empty() {
        let names = withdraw.names(slug);
        match withdraw.withdraw(api, slug, number).await {
            Ok(()) => {
                rest.done(withdrawn(&names));
                sent = true;
            }
            Err(e) => {
                let step = format!("withdraw the review request of {}", names.join(", "));
                rest.failed(step, e, |cmd| {
                    names.iter().fold(cmd, |cmd, name| cmd.flag_value("--remove-reviewer", name))
                })?;
            }
        }
    }
    if !sent {
        return Ok(pr);
    }
    let now = match api.repo().get_pull_request(&slug.owner, &slug.name, number.get()).await {
        Ok(now) => now,
        Err(e) => {
            // The requests were accepted. What is not known is whether each was taken.
            rest.failed_apart(&format!("read #{number} back"), e, Some(view.into()))?;
            return Ok(pr);
        }
    };
    let missed = ask.that_are(false, &now, slug);
    let step = format!("ask {} to review", missed.join(", "));
    let why = format!("Forgejo accepted it, and shows no request to {}", missed.join(", "));
    correct(rest, &asked, (ask.names(slug), missed), &step, &why)?;
    let missed = withdraw.that_are(true, &now, slug);
    let step = format!("withdraw the review request of {}", missed.join(", "));
    let why = format!("Forgejo accepted it, and still shows the request to {}", missed.join(", "));
    correct(rest, &withdrawn, (withdraw.names(slug), missed), &step, &why)?;
    Ok(now)
}

/// Where a step that was `done` for `all` did nothing for those `missed`, report it so.
fn correct(
    rest: &mut Rest,
    done: &dyn Fn(&[String]) -> String,
    (all, missed): (Vec<String>, Vec<String>),
    step: &str,
    why: &str,
) -> Result<()> {
    if missed.is_empty() || !rest.did(&done(&all)) {
        return Ok(());
    }
    rest.not_done(&done(&all));
    let made: Vec<String> = all.into_iter().filter(|name| !missed.contains(name)).collect();
    if !made.is_empty() {
        rest.done(done(&made));
    }
    rest.failed_apart(step, usage(why), None)
}

/// Who `pr` is waiting for: the users, then the teams as `ORG/TEAM`.
pub fn requested(pr: &PullRequest) -> Vec<String> {
    let base = pr.base.as_ref().and_then(|b| b.repo.as_ref()).and_then(|r| r.owner.as_ref());
    let owner = base.map_or("", |o| o.login.as_str());
    let users = pr.requested_reviewers.iter().map(|u| u.login.clone());
    users.chain(pr.requested_reviewers_teams.iter().map(|t| team_path(t, owner))).collect()
}

/// `team` as `ORG/TEAM`. Forgejo leaves the organization out here, and it is `owner`, the
/// repository's: no other one's team can be asked.
pub fn team_path(team: &Team, owner: &str) -> String {
    if owner.is_empty() { team.name.clone() } else { format!("{owner}/{}", team.name) }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::error::render;
    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;
    use serde_json::{Value, json};

    use crate::cmd::support::testing as t;

    const AT: &str = "/api/v1/repos/acme/r/pulls/5";
    const OPEN: &str = "/api/v1/repos/acme/r/pulls";
    const REQUESTS: &str = "/api/v1/repos/acme/r/pulls/5/requested_reviewers";
    const ISSUE: &str = "/api/v1/repos/acme/r/issues/5";

    /// #5 in `acme/r`, with `fields` over what it has: a review asked of `ann`, the label `bug` and
    /// the milestone `1.0`.
    fn pr(fields: Value) -> String {
        let side = |name: &str| json!({"ref": name, "sha": "abc", "repo": {"full_name": "acme/r", "owner": {"login": "acme"}}});
        let mut pr = json!({
            "id": 50, "number": 5, "title": "t", "state": "open", "body": "",
            "html_url": "https://forge.test/acme/r/pulls/5",
            "requested_reviewers": [{"login": "ann"}],
            "labels": [{"id": 1, "name": "bug"}],
            "milestone": {"id": 4, "title": "1.0"},
            "head": side("fix"), "base": side("main"),
        });
        for (name, value) in fields.as_object().expect("fields") {
            pr[name] = value.clone();
        }
        pr.to_string()
    }

    /// Forgejo with #5 as `before`, and as `after` once anything was written, which is also what
    /// each `PATCH` answers. `acme` is an organization with the team `core`.
    fn forge(before: &str, after: &str) -> FakeTransport {
        let (before, after) = (before.to_owned(), after.to_owned());
        let wrote = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ok = |body: &str| Canned::json(200, body.to_owned());
        let answer = |status: u16| {
            let (wrote, after) = (Arc::clone(&wrote), after.clone());
            move |_: &forgejo_core::http::transport::RecordedCall| {
                wrote.store(true, std::sync::atomic::Ordering::Relaxed);
                if status == 204 { t::empty() } else { Canned::json(status, after.clone()) }
            }
        };
        let fake =
            t::on(t::transport(), "GET", "/api/v1/orgs/acme", ok(r#"{"id":1,"name":"acme"}"#));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/orgs/acme/teams",
            t::one_page(r#"[{"id":7,"name":"core"}]"#),
        );
        let fake = t::on(fake, "GET", "/api/v1/user", ok(r#"{"login":"me"}"#));
        let fake = t::on_fn(fake, "POST", OPEN, answer(201));
        let fake = t::on_fn(fake, "PATCH", AT, answer(201));
        let fake = t::on_fn(fake, "PATCH", ISSUE, answer(201));
        let fake = t::on_fn(fake, "DELETE", REQUESTS, answer(204));
        let post = answer(201);
        let fake = t::on_fn(fake, "POST", REQUESTS, move |c| {
            post(c);
            Canned::json(201, "[]")
        });
        t::on_fn(fake, "GET", AT, move |_| {
            let now =
                if wrote.load(std::sync::atomic::Ordering::Relaxed) { &after } else { &before };
            Canned::json(200, now.clone())
        })
    }

    struct Ran {
        code: i32,
        out: String,
        said: String,
        /// `METHOD path body`, of each write.
        writes: Vec<String>,
    }

    fn run(argv: &[&str], fake: FakeTransport) -> Ran {
        let fake = Arc::new(fake);
        let argv: Vec<&str> = argv.iter().copied().chain(["-R", "acme/r"]).collect();
        let (result, out) = t::run_captured(&argv, Arc::clone(&fake), t::checkout);
        let (code, said) = match &result {
            Ok(()) => (0, String::new()),
            Err(e) => (e.exit_code(), render::render(e, render::Color::Never)),
        };
        let writes = fake.calls().into_iter().filter(|c| c.method != "GET").map(|c| {
            let at = c.path.trim_start_matches("/api/v1/repos/acme/r/").to_owned();
            format!("{} {at} {}", c.method, c.body_str()).trim_end().to_owned()
        });
        Ran { code, out, said, writes: writes.collect() }
    }

    fn asked(who: &[&str], teams: &[&str]) -> Value {
        let of = |key: &str, names: &[&str]| -> Vec<Value> {
            names.iter().map(|n| json!({ key: n })).collect()
        };
        json!({"requested_reviewers": of("login", who), "requested_reviewers_teams": of("name", teams)})
    }

    const CREATE: [&str; 9] = ["pr", "create", "--title", "t", "-b", "b", "-B", "main", "-Hfix"];

    /// Users and teams go in their own fields, a half with nobody in it in neither, and a reviewer
    /// already asked is not in the request: Forgejo adds to who is there.
    #[test]
    fn reviewers_are_added_and_withdrawn_and_never_replaced() {
        let after = pr(asked(&["ann", "bob", "me"], &["core"]));
        let argv = [
            "pr",
            "edit",
            "5",
            "--add-reviewer",
            "bob",
            "--add-reviewer",
            "@me",
            "--add-reviewer",
            "acme/core",
        ];
        let ran = run(&argv, forge(&pr(json!({})), &after));
        assert_eq!(
            (ran.code, ran.out.as_str()),
            (0, "https://forge.test/acme/r/pulls/5\n"),
            "{}",
            ran.said
        );
        assert_eq!(
            ran.writes,
            [
                r#"POST pulls/5/requested_reviewers {"reviewers":["bob","me"],"team_reviewers":["core"]}"#
            ]
        );

        let argv = ["pr", "edit", "5", "--remove-reviewer", "ann"];
        let ran = run(&argv, forge(&pr(json!({})), &pr(asked(&[], &[]))));
        assert_eq!(ran.code, 0, "{}", ran.said);
        assert_eq!(ran.writes, [r#"DELETE pulls/5/requested_reviewers {"reviewers":["ann"]}"#]);

        let argv: Vec<&str> = CREATE.into_iter().chain(["-r", "bob", "-r", "acme/core"]).collect();
        let ran = run(&argv, forge("", &after));
        assert_eq!(ran.code, 0, "{}", ran.said);
        assert_eq!(
            ran.writes[1..],
            [r#"POST pulls/5/requested_reviewers {"reviewers":["bob"],"team_reviewers":["core"]}"#]
        );
    }

    /// Bug this prevents: "asked acme/core" of a request Forgejo answered 201 and dropped.
    #[test]
    fn a_reviewer_forgejo_passed_over_is_an_error_after_the_pull_request() {
        let after = pr(asked(&["bob"], &[]));
        let more = ["-r", "bob", "-r", "acme/core"];
        let argv: Vec<&str> = CREATE.into_iter().chain(more).collect();
        let ran = run(&argv, forge("", &after));
        assert_eq!((ran.code, ran.out.as_str()), (1, "https://forge.test/acme/r/pulls/5\n"));
        assert!(
            ran.said.contains("ask acme/core to review: Forgejo accepted it, and shows no"),
            "{}",
            ran.said
        );

        let argv = [
            "pr",
            "edit",
            "5",
            "--add-reviewer",
            "bob",
            "--add-reviewer",
            "acme/core",
            "--json=number",
        ];
        let ran = run(&argv, forge(&pr(json!({})), &after));
        assert_eq!(ran.code, 1, "{}", ran.out);
        assert!(ran.said.contains("a review of #5 was asked of bob, but"), "{}", ran.said);
        assert!(ran.said.contains("ask acme/core to review"), "{}", ran.said);

        let argv = ["pr", "edit", "5", "--remove-reviewer", "ann"];
        let ran = run(&argv, forge(&pr(json!({})), &pr(json!({}))));
        assert_eq!(ran.code, 2, "{}", ran.out);
        assert!(ran.said.contains("still shows the request to ann"), "{}", ran.said);
    }

    /// A team that cannot be asked, or that there is not, costs no pull request, no title and no
    /// text: Forgejo would find out once it had asked the others, or not at all.
    #[test]
    fn a_team_that_cannot_review_is_refused_before_anything_is_written() {
        for (team, code, said) in [
            ("other/core", 2, "only a team of acme can review pull requests in acme/r"),
            ("acme/nope", 5, "nope"),
        ] {
            // Nor does the editor open: `-e` would say that there is no terminal.
            let edit = ["pr", "edit", "5", "-e", "--add-reviewer", team];
            let create = ["pr", "create", "-e", "-B", "main", "-Hfix", "-r", team];
            for argv in [&edit[..], &create] {
                let ran = run(argv, forge(&pr(json!({})), &pr(json!({}))));
                assert_eq!(ran.code, code, "{argv:?}: {}", ran.said);
                assert!(ran.said.contains(said), "{argv:?}: {}", ran.said);
                assert!(ran.writes.is_empty(), "{argv:?}: {:?}", ran.writes);
            }
        }
        let user = t::on(t::transport(), "GET", AT, Canned::json(200, pr(json!({}))));
        let user =
            t::on(user, "GET", "/api/v1/orgs/acme", Canned::json(404, r#"{"message":"no"}"#));
        let user =
            t::on(user, "GET", "/api/v1/users/acme", Canned::json(200, r#"{"login":"acme"}"#));
        let ran = run(&["pr", "edit", "5", "--add-reviewer", "acme/core"], user);
        assert_eq!(ran.code, 2, "{}", ran.said);
        assert!(ran.said.contains("which has no teams"), "{}", ran.said);

        // Yours and `@me`, once it is known who that is.
        let argv = ["pr", "edit", "5", "--add-reviewer", "@me", "--remove-reviewer", "ME"];
        let ran = run(&argv, forge(&pr(json!({})), &pr(json!({}))));
        assert!(ran.code == 2 && ran.writes.is_empty(), "{} {:?}", ran.said, ran.writes);
    }

    /// Bug this prevents: `pr edit --title x --add-reviewer bob` answering `HTTP 422` alone, as
    /// if the title had not changed.
    #[test]
    fn what_was_changed_before_a_step_failed_is_said_and_the_rest_goes_on() {
        let refused = Canned::json(422, r#"{"message":"Reviewer can't read"}"#);
        let forge = || t::on(t::transport(), "POST", REQUESTS, refused.clone());
        let inner = |fake: FakeTransport| {
            let fake = t::on(fake, "GET", AT, Canned::json(200, pr(json!({}))));
            let fake = t::on(fake, "PATCH", ISSUE, Canned::json(201, "{}"));
            t::on(fake, "PATCH", AT, Canned::json(201, pr(json!({}))))
        };
        let argv = ["pr", "edit", "5", "--title", "x", "--add-reviewer", "bob", "--base", "main"];
        let ran = run(&argv, inner(forge()));
        assert_eq!(ran.code, 1, "{}", ran.out);
        assert!(ran.said.contains("#5 was updated"), "{}", ran.said);
        assert!(
            ran.said.contains("fjo pr edit 5 --host forge.test -R acme/r --add-reviewer bob"),
            "{}",
            ran.said
        );
        assert_eq!(
            ran.writes,
            [
                r#"PATCH pulls/5 {"title":"x","base":"main"}"#,
                r#"POST pulls/5/requested_reviewers {"reviewers":["bob"]}"#
            ]
        );
        // Alone, it is the command's own failure.
        let ran = run(&["pr", "edit", "5", "--add-reviewer", "bob"], inner(forge()));
        assert!(ran.code != 0 && ran.out.is_empty(), "{} {}", ran.code, ran.out);
        assert!(!ran.said.contains("was updated"), "{}", ran.said);
    }

    /// The maintainers' access has no field in the request that opens a pull request, and is off
    /// for each the API makes.
    #[test]
    fn the_maintainers_access_is_a_second_request_and_only_where_it_differs() {
        let on = json!({"allow_maintainer_edit": true});
        let create = |flag: &'static str| CREATE.into_iter().chain([flag]).collect::<Vec<_>>();
        let forge = |made: Value, after: &Value| {
            let fake = t::on(t::transport(), "POST", OPEN, Canned::json(201, pr(made)));
            t::on(fake, "PATCH", AT, Canned::json(201, pr(after.clone())))
        };
        let ran = run(&create("--maintainer-edit"), forge(json!({}), &on));
        assert_eq!(ran.code, 0, "{}", ran.said);
        assert_eq!(ran.writes[1..], [r#"PATCH pulls/5 {"allow_maintainer_edit":true}"#]);
        let ran = run(&create("--no-maintainer-edit"), forge(json!({}), &on));
        assert_eq!((ran.code, ran.writes.len()), (0, 1), "{}", ran.said);
        let ran = run(&create("--no-maintainer-edit"), forge(on.clone(), &json!({})));
        assert_eq!(ran.writes[1..], [r#"PATCH pulls/5 {"allow_maintainer_edit":false}"#]);
        // Dropped, or refused: the pull request is there and printed.
        let ran = run(&create("--maintainer-edit"), forge(json!({}), &json!({})));
        assert_eq!((ran.code, ran.out.as_str()), (1, "https://forge.test/acme/r/pulls/5\n"));

        let no = Canned::json(403, r#"{"message":"user not allowed to do this action"}"#);
        let fake = t::on(t::transport(), "PATCH", AT, no);
        let fake = t::on(fake, "GET", AT, Canned::json(200, pr(json!({}))));
        let ran = run(&["pr", "edit", "5", "--maintainer-edit"], fake);
        assert!(ran.said.contains("only the author of a pull request"), "{}", ran.said);
    }

    /// The labels of an AGit pull request go in no push option. What sets them names it.
    #[test]
    fn a_push_says_how_to_set_what_it_cannot_carry() {
        fn pushed() -> forgejo_core::context::git::FakeGit {
            use forgejo_core::context::git::GitOutput;
            let said = "remote:   https://forge.test/acme/r/pulls/5\n".to_owned();
            t::checkout().with_response(GitOutput { stderr: said, ..GitOutput::success() })
        }
        let argv = [
            "pr",
            "create",
            "--agit",
            "--remote=origin",
            "-B",
            "main",
            "--topic",
            "t",
            "--title",
            "T",
            "-b",
            "B",
            "-R",
            "acme/r",
            "-l",
            "a b",
            "-a",
            "@me",
            "-m",
            "1.0",
        ];
        let fake = || Arc::new(forge(&pr(json!({})), &pr(json!({}))));
        let said = t::run_both(&argv, &fake(), pushed);
        let edit = "`fjo pr edit 5 --host forge.test -R acme/r --add-assignee @me --add-label 'a b' --milestone 1.0`";
        assert!(said.err.contains(edit), "{}", said.err);
        // Nothing was opened, so there is nothing to set them on.
        let argv: Vec<&str> = argv.into_iter().chain(["--dry-run"]).collect();
        let said = t::run_both(&argv, &fake(), pushed);
        assert!(!said.err.contains("pr edit"), "{}", said.err);
    }
}
