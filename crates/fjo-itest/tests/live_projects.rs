//! Layer 0 and `fjo project`, against a real Forgejo.
//!
//! # Why none of this can be covered by a `FakeTransport`
//!
//! Everything layer 0 rests on is a fact about Forgejo that no specification states, because
//! Projects has no REST API and the routes behind the board UI are not described anywhere. A
//! mock answers with whatever the test author believed, so it agrees with itself by
//! construction — and the whole risk of this layer is that the author's belief is wrong. Four
//! beliefs in particular are load-bearing, and each was wrong at least once while this was being
//! written:
//!
//! * the session cookie is `session` (Gitea's `i_like_gitea`, which most documentation on the
//!   internet names, matches nothing on Forgejo);
//! * the web forms take lowercase field names, not the capitalised Go struct fields;
//! * `POST` to a web route with neither `Origin` nor `Sec-Fetch-Site` passes Forgejo's
//!   cross-origin protection, so there is no CSRF token to scrape; and
//! * a `303` to `/user/login` — never a `401` — is the only signal that a session has lapsed.
//!
//! These run against the pinned image, which is what turns a Forgejo release that changes any of
//! them into a red test rather than a user's bug report. That pin is layer 0's entire safety
//! story: see `docs/layers.md`.
//!
//! # What these caught, and why the fixture alone was not enough
//!
//! These were written before they could run, and the first thing they found was a bug no unit
//! test could have: `fjo` stored the **pre-authentication** session id.
//!
//! Forgejo's sign-in calls `RegenerateSession`, a session-fixation defence that issues a fresh
//! session id *after* writing the user id, so the response sets the cookie twice — the first
//! anonymous, the second signed in. Reading the first yielded a session that was perfectly
//! valid and perfectly anonymous, so every public route worked and every private one answered
//! **404** rather than a 401 or a redirect. Nothing in the lapsed-session path fired, because
//! the server never said "signed out".
//!
//! That is the shape of bug this file exists for: it needs a real server, a real sign-in, and a
//! *private* repository, and it is invisible to a `FakeTransport` answering whatever the test
//! author believed. It also explains why the captured board fixture did not reveal it — that
//! page was fetched with a session obtained by `curl`, which keeps the last cookie as a browser
//! does.
//!
//! # The environment is built from scratch, deliberately
//!
//! Every command below runs with `FJO_TOKEN` and `FORGEJO_TOKEN` *removed*. An environment token
//! would satisfy the API half of these commands without the stored web session being consulted
//! at all, and the suite would pass with the feature entirely broken. The same reasoning is
//! written out in `live_oauth.rs`, which found it first.

use std::path::PathBuf;

use fjo_itest::{Instance, TestRepo, cover, fjo_bin, instance_or_skip};

/// Every field of `project view`, which a bare `--json` would only list.
const BOARD: &str = "id,title,columns";

/// A configuration directory of its own, so a stored session cannot leak between tests.
struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("fjo-itest-projects-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch configuration directory");
        Self { dir }
    }

    fn hosts_toml(&self) -> String {
        std::fs::read_to_string(self.dir.join("hosts.toml")).unwrap_or_default()
    }

    fn write_hosts_toml(&self, contents: &str) {
        std::fs::write(self.dir.join("hosts.toml"), contents).expect("writable scratch");
    }

    /// Break one field of the stored session document, whichever way TOML escaped it.
    ///
    /// Asserts that something actually changed. Without that, a quoting mismatch makes the
    /// corruption a no-op and the test then exercises a healthy credential while claiming to
    /// exercise a broken one -- which is exactly what happened the first time.
    fn corrupt(&self, field: &str) {
        let before = self.hosts_toml();
        let mut after = before.clone();
        for pattern in [format!(r#""{field}":""#), format!(r#""{field}":""#)] {
            let broken = format!("{pattern}dead-");
            after = after.replace(&pattern, &broken);
        }
        assert_ne!(
            before, after,
            "expected a {field} in the stored document to corrupt, found none in:\n{before}"
        );
        self.write_hosts_toml(&after);
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct Session {
    scratch: Scratch,
}

impl Session {
    /// Sign in with a password, the way a user would, and confirm the credential landed.
    fn login(inst: &Instance, tag: &str, pass: &str) -> Self {
        let scratch = Scratch::new(tag);
        let me = Self { scratch };
        // `--login` is how a non-interactive sign-in names the account. The suite runs with no
        // terminal, which is exactly the shape CI has.
        let (code, out, err) = me.run_stdin(
            &["auth", "login", "--host", &inst.base_url, "--login", &inst.user, "--with-password"],
            Some(pass),
        );
        assert_eq!(code, Some(0), "sign-in failed\nstdout: {out}\nstderr: {err}");
        assert!(
            me.scratch.hosts_toml().contains("web_session"),
            "the web credential should be in hosts.toml:\n{}",
            me.scratch.hosts_toml()
        );
        me
    }

    /// A second machine: its own configuration directory, nothing signed in.
    fn fresh(tag: &str) -> Self {
        Self { scratch: Scratch::new(tag) }
    }

    fn run(&self, args: &[&str]) -> (Option<i32>, String, String) {
        self.run_stdin(args, None)
    }

    fn run_stdin(&self, args: &[&str], stdin: Option<&str>) -> (Option<i32>, String, String) {
        use std::io::Write;
        use std::process::Stdio;

        let mut cmd = fjo_testenv::command(fjo_bin());
        cmd.args(args)
            .env("FJO_CONFIG_DIR", &self.scratch.dir)
            // The file store, so the test can inspect and corrupt the stored credential. A
            // keyring is not available in CI and would make this test skip silently.
            .env("FJO_CREDENTIAL_STORE", "file")
            .env("FJO_PROMPT_DISABLED", "1")
            .env("NO_COLOR", "1")
            // See the module comment: an environment token would hide a broken session.
            .env_remove("FJO_TOKEN")
            .env_remove("FORGEJO_TOKEN")
            .env_remove("FJO_WEB_SESSION")
            .env_remove("FJO_HOST")
            .env_remove("FORGEJO_HOST")
            .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().expect("the fjo binary should be executable");
        if let Some(text) = stdin {
            let pipe = child.stdin.as_mut().expect("a piped stdin");
            pipe.write_all(text.as_bytes()).expect("writable stdin");
        }
        let out = child.wait_with_output().expect("the command should finish");
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }
}

/// Enable the Projects unit on a repository. It is off by default on a fresh repo, and every
/// project route answers 404 until it is on — which looks exactly like a wrong URL.
fn enable_projects(repo: &TestRepo<'_>) {
    let (code, body) = repo.api("PATCH", "", Some(r#"{"has_projects":true}"#));
    assert!((200..300).contains(&code), "enabling the projects unit failed ({code}): {body}");
}

fn password_or_skip(inst: &Instance) -> Option<&'static str> {
    match inst.web_password() {
        Some(p) => Some(p),
        None => {
            eprintln!(
                "SKIPPED: attached to a pre-existing instance, so there is no web password to \
                 sign in with"
            );
            None
        }
    }
}

/// The whole point of the layer: a credential that reaches a route the API does not have.
///
/// Deliberately asserts the *negative* first. If `/api/v1` could serve a board, none of this
/// code would need to exist, and a future Forgejo that adds the endpoint should make this test
/// fail loudly so the layer can be retired rather than silently kept.
#[test]
fn the_api_has_no_projects_endpoint_but_the_web_session_reaches_one() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["auth login"]);
    let Some(pass) = password_or_skip(inst) else { return };

    let repo = TestRepo::create_initialized(inst, "web-session");
    enable_projects(&repo);

    // The premise. If this starts returning 200, upstream shipped the API and layer 0's
    // project half is retirable -- see the retirement note in docs/layers.md.
    let (api_code, _) = repo.api("GET", "/projects", None);
    assert!(
        !(200..300).contains(&api_code),
        "the REST API unexpectedly served a projects endpoint ({api_code}); if upstream has \
         added it, layer 0's project half is retirable -- see docs/layers.md"
    );

    let s = Session::login(inst, "reaches", pass);
    let (code, out, err) = s.run(&["web", "GET", &format!("{}/projects", repo.slug()), "-i"]);
    assert_eq!(code, Some(0), "stdout: {out}\nstderr: {err}");
    assert!(
        out.contains("200") && !out.contains("/user/login"),
        "a signed-in request should render the board page, not bounce to the login form:\n{out}"
    );
}

/// A board, built and read back entirely through `fjo project`.
///
/// This is the test that pins the route shapes and the form field names together: every one of
/// them was wrong in the first draft of the design, and each would have produced a plausible
/// looking 200 or a silent no-op rather than an error.
#[test]
fn a_board_round_trips_through_the_porcelain() {
    let inst = instance_or_skip!();
    cover!(porcelain: [
        "project create",
        "project list",
        "project view",
        "project column add",
        "project card add",
        "project card move",
        "project delete"
    ]);
    let Some(pass) = password_or_skip(inst) else { return };

    let repo = TestRepo::create_initialized(inst, "board");
    enable_projects(&repo);
    let (code, body) = repo.api(
        "POST",
        "/issues",
        Some(r#"{"title":"Fix <script> & \"quotes\"","body":"an entity-bearing title"}"#),
    );
    assert!((200..300).contains(&code), "seeding an issue failed ({code}): {body}");

    let s = Session::login(inst, "board", pass);
    let r = repo.flag();
    let repo_flag: [&str; 2] = [r[0].as_str(), r[1].as_str()];

    let run = |args: &[&str]| {
        let mut full = args.to_vec();
        full.extend_from_slice(&repo_flag);
        let (code, out, err) = s.run(&full);
        assert_eq!(code, Some(0), "`fjo {}` failed\nstdout: {out}\nstderr: {err}", args.join(" "));
        out
    };

    run(&["project", "create", "Roadmap", "--from-template", "basic-kanban"]);
    let listed = run(&["project", "list"]);
    assert!(listed.contains("Roadmap"), "the new board should be listed:\n{listed}");

    run(&["project", "column", "add", "Roadmap", "Review", "--hex", "#1f883d"]);
    run(&["project", "card", "add", "1", "--project", "Roadmap"]);
    run(&["project", "card", "move", "1", "--to", "Review"]);

    // A pull request is a card too, by its number.
    let (code, body) = repo.api(
        "POST",
        "/contents/card.txt",
        Some(r#"{"content":"eA==","message":"a change","new_branch":"card"}"#),
    );
    assert_eq!(code, 201, "seeding a branch failed: {body}");
    let (code, body) = repo.api(
        "POST",
        "/pulls",
        Some(r#"{"title":"a pull request","head":"card","base":"main"}"#),
    );
    assert_eq!(code, 201, "opening a pull request failed: {body}");
    run(&["project", "card", "add", "2", "--project", "Roadmap"]);

    // Read the board back through the parser, and assert on the structure rather than on a
    // substring: a parser that found nothing would still "contain" very little and pass a
    // laxer check.
    let json = run(&["project", "view", "Roadmap", "--json", BOARD]);
    let board: serde_json::Value = serde_json::from_str(&json)
        .unwrap_or_else(|e| panic!("view --json is not JSON: {e}\n{json}"));

    let columns = board["columns"].as_array().expect("a columns array");
    assert!(columns.len() >= 5, "basic-kanban plus one added column:\n{json}");

    let review = columns
        .iter()
        .find(|c| c["title"] == "Review")
        .unwrap_or_else(|| panic!("the added column should be present:\n{json}"));
    assert_eq!(review["color"], "#1f883d", "the custom colour should survive the round trip");

    let on_board = |title: &str| {
        let cards = columns.iter().filter_map(|c| c["cards"].as_array()).flatten();
        cards.filter(|c| c["title"] == title).count()
    };
    assert_eq!(on_board("a pull request"), 1, "the pull request should be a card:\n{json}");

    let cards = review["cards"].as_array().expect("a cards array");
    assert_eq!(cards.len(), 1, "the card should have moved into Review:\n{json}");
    // The title is entity-escaped in the markup; a parser that skipped decoding would return
    // `Fix &lt;script&gt; &amp; &#34;quotes&#34;` and look almost right.
    assert_eq!(
        cards[0]["title"], "Fix <script> & \"quotes\"",
        "card titles must be entity-decoded"
    );

    run(&["project", "delete", "Roadmap", "--yes"]);
}

/// An issue and a pull request put on a board while they are made or edited, moved to another
/// board, and taken off it.
///
/// Bug this prevents: the id of the pull request sent for the id of its issue. Forgejo answers
/// 200 to both, and puts another issue on the board.
#[test]
fn issues_and_pulls_are_put_on_a_board_from_create_and_edit() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["issue create", "issue edit", "pr create", "pr edit"]);
    let Some(pass) = password_or_skip(inst) else { return };

    let repo = TestRepo::create_initialized(inst, "boardset");
    enable_projects(&repo);
    let s = Session::login(inst, "boardset", pass);
    // Beside the session, a token: an issue is written through the API, its board is not.
    let (code, _, err) = s.run_stdin(
        &["auth", "login", "--host", &inst.base_url, "--login", &inst.user, "--with-token"],
        Some(&inst.token),
    );
    assert_eq!(code, Some(0), "adding a token failed: {err}");
    let r = repo.flag();
    let run = |args: &[&str]| {
        let full: Vec<&str> = args.iter().copied().chain(r.iter().map(String::as_str)).collect();
        let (code, out, err) = s.run(&full);
        assert_eq!(code, Some(0), "`fjo {}` failed\nstdout: {out}\nstderr: {err}", args.join(" "));
        out
    };
    let cards = |board: &str| {
        let out = run(&["project", "view", board, "--json", BOARD]);
        let board: serde_json::Value = serde_json::from_str(&out).expect("a board");
        let mut on: Vec<i64> = board["columns"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|c| c["cards"].as_array().cloned().unwrap_or_default())
            .filter_map(|c| c["number"].as_i64())
            .collect();
        on.sort_unstable();
        on
    };

    run(&["project", "create", "Roadmap", "--from-template", "basic-kanban"]);
    run(&["project", "create", "Later", "--from-template", "basic-kanban"]);
    run(&["issue", "create", "--title", "first", "-b", "x", "-p", "Roadmap"]);
    run(&["issue", "create", "--title", "second", "-b", "x"]);
    let (code, body) = repo.api(
        "POST",
        "/contents/card.txt",
        Some(r#"{"content":"eA==","message":"a change","new_branch":"card"}"#),
    );
    assert!((200..300).contains(&code), "seeding a branch failed ({code}): {body}");
    run(&[
        "pr", "create", "-H", "card", "-B", "main", "--title", "third", "-b", "", "-p", "Roadmap",
    ]);
    assert_eq!(cards("Roadmap"), [1, 3]);

    run(&["issue", "edit", "1", "-p", "Later"]);
    run(&["issue", "edit", "2", "-p", "Later"]);
    run(&["pr", "edit", "3", "-p", "later"]);
    assert_eq!(cards("Later"), [1, 2, 3]);
    assert_eq!(cards("Roadmap"), [0i64; 0], "an issue is on one board at a time");

    run(&["issue", "edit", "1", "--remove-project"]);
    run(&["pr", "edit", "3", "--remove-project"]);
    assert_eq!(cards("Later"), [2]);
}

/// The board verbs that change a board in place: `edit`, `create --update-existing`, `card remove`,
/// and closing and deleting two boards in one call.
///
/// What it pins about the server: the edit form replaces the title, the description and the card
/// type together, so what an edit does not name is still there after it; and an empty description
/// is ignored, which is why `edit` refuses one.
#[test]
fn boards_can_be_edited_and_cards_removed() {
    let inst = instance_or_skip!();
    cover!(porcelain: [
        "project edit",
        "project card remove",
        "project create",
        "project close",
        "project delete",
        "project view",
        "project list"
    ]);
    let Some(pass) = password_or_skip(inst) else { return };
    let repo = TestRepo::create_initialized(inst, "boardedit");
    enable_projects(&repo);
    let (code, body) = repo.api("POST", "/issues", Some(r#"{"title":"a card"}"#));
    assert!((200..300).contains(&code), "seeding an issue failed ({code}): {body}");
    let s = Session::login(inst, "boardedit", pass);
    let slug = repo.slug();
    let fjo = |args: &[&str]| s.run(&[args, &["-R", &slug]].concat());
    let run = |args: &[&str]| {
        let (code, out, err) = fjo(args);
        assert_eq!(code, Some(0), "`fjo {}` failed\nstdout: {out}\nstderr: {err}", args.join(" "));
        out
    };
    let refused = |args: &[&str]| {
        let (code, _, err) = fjo(args);
        assert_eq!(code, Some(2), "`fjo {}`: {err}", args.join(" "));
        err
    };
    let id = {
        run(&[
            "project",
            "create",
            "Plan",
            "--description",
            "why <b> & \"how\"",
            "--card-type",
            "text-only",
            "--from-template",
            "basic-kanban",
        ]);
        run(&["project", "list", "--jq", ".[0].id"]).trim().to_owned()
    };
    // The form as Forgejo fills it in, in its own escaping.
    let form = || run(&["web", "GET", &format!("{slug}/projects/{id}/edit")]);
    let holds = |title: &str, description: &str, card_type: &str| {
        let form = form();
        for part in [
            format!("value=\"{title}\""),
            format!(">{description}</textarea>"),
            format!("name=\"card_type\" value=\"{card_type}\""),
        ] {
            assert!(form.contains(&part), "{part:?} is not in the form:\n{form}");
        }
    };
    let described = "why &lt;b&gt; &amp; &#34;how&#34;";
    holds("Plan", described, "text_only");

    refused(&["project", "create", "plan"]);
    run(&["project", "create", "plan", "--update-existing", "--card-type", "images-and-text"]);
    holds("Plan", described, "images_and_text");
    // A change to a board takes its exact title.
    refused(&["project", "edit", "PLAN", "--title", "Plan B"]);
    run(&["project", "edit", "Plan", "--title", "Plan B"]);
    holds("Plan B", described, "images_and_text");

    // If this ever clears it, the refusal of an empty description can go.
    let path = format!("{slug}/projects/{id}/edit");
    let (code, _, err) = fjo(&[
        "web",
        "POST",
        &path,
        "-f",
        "title=Plan B",
        "-f",
        "content=",
        "-f",
        "card_type=text_only",
    ]);
    assert_eq!(code, Some(0), "{err}");
    holds("Plan B", described, "text_only");
    refused(&["project", "edit", "Plan B", "--description", ""]);

    run(&["project", "create", "Other"]);
    refused(&["project", "edit", "Other", "--title", "plan b"]);
    run(&["project", "card", "add", "1", "--project", "Plan B"]);
    let err = refused(&["project", "card", "remove", "1", "--project", "Other"]);
    assert!(err.contains("Plan B"), "which board it is on: {err}");
    run(&["project", "card", "remove", "1"]);
    let json = run(&["project", "view", "Plan B", "--json", "columns"]);
    assert!(!json.contains("a card"), "the card is still on the board:\n{json}");
    refused(&["project", "card", "remove", "1"]);

    refused(&["project", "close", "Plan B", "Othr"]);
    run(&["project", "close", "Plan B", "Other"]);
    let closed =
        run(&["project", "list", "-s", "closed", "--jq", "map(.title) | sort | join(\",\")"]);
    assert_eq!(closed.trim(), "Other,Plan B");
    // A closed board of a repository stays closed when it is edited.
    run(&["project", "edit", "Plan B", "--title", "Plan C"]);
    assert_eq!(run(&["project", "list", "--jq", "length"]).trim(), "0");
    run(&["project", "delete", "Plan C", "Other", "--yes"]);
    assert_eq!(run(&["project", "list", "-s", "all", "--jq", "length"]).trim(), "0");
}

/// An organisation's boards, whose routes are not the repository's in two ways: an issue is put on
/// one through its own repository, and an edit opens one that is closed.
#[test]
fn an_organisations_board_takes_an_issue_and_stays_closed_when_edited() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["project edit", "project card add", "project card move", "project card remove"]);
    let Some(pass) = password_or_skip(inst) else { return };
    let org = inst.unique_repo_name("boardorg");
    let (code, body) = inst.api("POST", "orgs", Some(&format!(r#"{{"username":"{org}"}}"#)));
    assert_eq!(code, 201, "{body}");
    let (code, body) =
        inst.api("POST", &format!("orgs/{org}/repos"), Some(r#"{"name":"r","auto_init":true}"#));
    assert_eq!(code, 201, "{body}");
    let (code, body) =
        inst.api("POST", &format!("repos/{org}/r/issues"), Some(r#"{"title":"a card"}"#));
    assert_eq!(code, 201, "{body}");

    let s = Session::login(inst, "boardorg", pass);
    let slug = format!("{org}/r");
    let run = |args: &[&str]| {
        let (code, out, err) = s.run(&[args, &["-R", &slug]].concat());
        assert_eq!(code, Some(0), "`fjo {}` failed\nstdout: {out}\nstderr: {err}", args.join(" "));
        out
    };
    let owner = ["--owner", org.as_str()];
    let on_org = |args: &[&str]| run(&[args, &owner].concat());

    on_org(&["project", "create", "Org", "--from-template", "basic-kanban"]);
    on_org(&["project", "card", "add", "1", "--project", "org", "--column", "Done"]);
    let done = r#".columns[] | select(.title == "Done") | .cards | length"#;
    assert_eq!(on_org(&["project", "view", "Org", "--jq", done]).trim(), "1");
    // Whose board it is need not be said: the issue's own page does.
    run(&["project", "card", "remove", "1"]);
    assert_eq!(on_org(&["project", "view", "Org", "--jq", done]).trim(), "0");

    on_org(&["project", "close", "Org"]);
    // What `edit` works around. If this ever leaves it closed, the second write can go.
    let id = on_org(&["project", "list", "-s", "closed", "--jq", ".[0].id"]);
    let path = format!("{org}/-/projects/{}/edit", id.trim());
    run(&["web", "POST", &path, "-f", "title=Org", "-f", "card_type=text_only"]);
    assert_eq!(on_org(&["project", "list", "--jq", ".[].title"]).trim(), "Org", "it was opened");

    on_org(&["project", "close", "Org"]);
    on_org(&["project", "edit", "Org", "--title", "Org 2"]);
    let closed = on_org(&["project", "list", "-s", "closed", "--jq", ".[].title"]);
    assert_eq!(closed.trim(), "Org 2", "the edit left it open");

    on_org(&["project", "delete", "Org 2", "--yes"]);
    inst.api("DELETE", &format!("repos/{slug}"), None);
    inst.api("DELETE", &format!("orgs/{org}"), None);
}

/// The reliability property: a dead session is renewed from the remember token without the user
/// noticing, and without a password.
///
/// The session is corrupted in the stored credential rather than invalidated server-side. Both
/// produce the same thing — a cookie Forgejo does not recognise, answered with `303` to
/// `/user/login` — and this way needs no surgery on the container's database.
#[test]
fn a_dead_session_is_renewed_silently_from_the_remember_token() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["auth login"]);
    let Some(pass) = password_or_skip(inst) else { return };

    let repo = TestRepo::create_initialized(inst, "remint");
    enable_projects(&repo);
    let s = Session::login(inst, "remint", pass);

    // Establish a working session first, so the failure below is the *renewal* path and not a
    // first-use path that happens to mint one.
    let (code, _, err) = s.run(&["web", "GET", &format!("{}/projects", repo.slug())]);
    assert_eq!(code, Some(0), "the first request should work: {err}");

    s.scratch.corrupt("session");

    // The command must simply work. No prompt, no error, no mention of signing in.
    let (code, out, err) = s.run(&["web", "GET", &format!("{}/projects", repo.slug())]);
    assert_eq!(code, Some(0), "a lapsed session should renew itself\nstdout: {out}\nstderr: {err}");
    assert!(
        !err.to_lowercase().contains("log in") && !err.to_lowercase().contains("password"),
        "renewal should be silent, but stderr said: {err}"
    );

    // Persisted, not merely used: a renewed session that is not written down makes the next
    // invocation mint another one, which is the failure `oauth_refresh`'s rule exists to prevent.
    let after = s.scratch.hosts_toml();
    assert!(
        !after.contains("dead-"),
        "the renewed session should have replaced the dead one on disk:\n{after}"
    );
}

/// A remember token that is itself dead cannot self-heal, and must say so in terms that name the
/// one command that fixes it.
#[test]
fn a_dead_remember_token_asks_for_a_password_rather_than_looping() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["auth login"]);
    let Some(pass) = password_or_skip(inst) else { return };

    let repo = TestRepo::create_initialized(inst, "expired");
    enable_projects(&repo);
    let s = Session::login(inst, "expired", pass);

    s.scratch.corrupt("session");
    s.scratch.corrupt("remember");

    let (code, out, err) = s.run(&["web", "GET", &format!("{}/projects", repo.slug())]);
    assert_ne!(code, Some(0), "a dead remember token must fail, not hang or succeed");
    let said = format!("{out}{err}");
    assert!(
        said.contains("--with-password"),
        "the error should name the command that fixes it:\n{said}"
    );
}

/// `fjo web` as the escape hatch: the raw JSON move the board's own JavaScript sends.
///
/// Pins the thing most likely to rot quietly — that a `POST` carrying neither `Origin` nor
/// `Sec-Fetch-Site` is accepted. If Forgejo ever reintroduces a CSRF token, this is the test
/// that says so.
#[test]
fn a_raw_json_move_is_accepted_without_any_csrf_token() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["project create", "project card add", "project view"]);
    let Some(pass) = password_or_skip(inst) else { return };

    let repo = TestRepo::create_initialized(inst, "rawmove");
    enable_projects(&repo);
    let (code, body) = repo.api("POST", "/issues", Some(r#"{"title":"raw move target"}"#));
    assert!((200..300).contains(&code), "seeding an issue failed ({code}): {body}");
    let issue: serde_json::Value = serde_json::from_str(&body).expect("an issue");
    let issue_id = issue["id"].as_i64().expect("an internal issue id");

    let s = Session::login(inst, "rawmove", pass);
    let r = repo.flag();

    // Build a board through the porcelain, then drive the move through layer 0 directly.
    let (code, _, err) = s.run(&[
        "project",
        "create",
        "Raw",
        "--from-template",
        "basic-kanban",
        r[0].as_str(),
        r[1].as_str(),
    ]);
    assert_eq!(code, Some(0), "creating the board failed: {err}");

    // The issue has to be ON the board before it can be moved between columns: Forgejo's
    // MoveIssues answers 500, not 4xx, when asked to move an issue the project does not hold.
    let (code, _, err) =
        s.run(&["project", "card", "add", "1", "--project", "Raw", r[0].as_str(), r[1].as_str()]);
    assert_eq!(code, Some(0), "putting the issue on the board failed: {err}");

    let (_, ids, _) =
        s.run(&["project", "view", "Raw", "--json", BOARD, r[0].as_str(), r[1].as_str()]);
    let board: serde_json::Value = serde_json::from_str(&ids).unwrap_or_default();
    let project_id = board["id"].as_i64().unwrap_or(1);
    let column_id =
        board["columns"][0]["id"].as_i64().expect("basic-kanban creates at least one column");

    let payload = format!(r#"{{"issues":[{{"issueID":{issue_id},"sorting":0}}]}}"#);
    let path = format!("{}/projects/{project_id}/{column_id}/move", repo.slug());
    let (code, out, err) = s.run_stdin(&["web", "POST", &path, "--input", "-"], Some(&payload));
    assert_eq!(
        code,
        Some(0),
        "a JSON move with no CSRF token should be accepted\nstdout: {out}\nstderr: {err}"
    );
}

/// The board's lifecycle verbs, and every column verb, driven against a real server.
///
/// One test rather than six because each needs the same board built first, and a board is four
/// requests to stand up. The `coverage-check` ratchet counts leaves driven, not tests written.
#[test]
fn a_boards_state_and_its_columns_can_be_changed_and_removed() {
    let inst = instance_or_skip!();
    cover!(porcelain: [
        "project close",
        "project reopen",
        "project column edit",
        "project column move",
        "project column delete",
        "project list"
    ]);
    let Some(pass) = password_or_skip(inst) else { return };

    let repo = TestRepo::create_initialized(inst, "lifecycle");
    let s = Session::login(inst, "lifecycle", pass);
    let r = repo.flag();
    let repo_flag: [&str; 2] = [r[0].as_str(), r[1].as_str()];

    let run = |args: &[&str]| {
        let mut full = args.to_vec();
        full.extend_from_slice(&repo_flag);
        let (code, out, err) = s.run(&full);
        assert_eq!(code, Some(0), "`fjo {}` failed\nstdout: {out}\nstderr: {err}", args.join(" "));
        out
    };

    run(&["project", "create", "Ops", "--from-template", "basic-kanban"]);

    // Columns: rename, recolour, reorder, remove.
    run(&["project", "column", "edit", "Ops", "Backlog", "--title", "Icebox", "--hex", "#c320f6"]);
    let json = run(&["project", "view", "Ops", "--json", BOARD]);
    let board: serde_json::Value = serde_json::from_str(&json).expect("a board");
    let icebox = board["columns"]
        .as_array()
        .expect("columns")
        .iter()
        .find(|c| c["title"] == "Icebox")
        .unwrap_or_else(|| panic!("the rename should have taken:\n{json}"));
    assert_eq!(icebox["color"], "#c320f6", "the colour should have taken too:\n{json}");

    run(&["project", "column", "move", "Ops", "Icebox", "--last"]);
    let json = run(&["project", "view", "Ops", "--json", BOARD]);
    let board: serde_json::Value = serde_json::from_str(&json).expect("a board");
    let titles: Vec<&str> = board["columns"]
        .as_array()
        .expect("columns")
        .iter()
        .filter_map(|c| c["title"].as_str())
        .collect();
    assert_eq!(titles.last(), Some(&"Icebox"), "--last should put it at the end: {titles:?}");

    // Icebox is the renamed Backlog, which is the board's DEFAULT column. Forgejo will not
    // delete that one, and answers a bare 500 rather than saying so, so fjo refuses first.
    let (code, _, err) = s.run(&[
        "project",
        "column",
        "delete",
        "Ops",
        "Icebox",
        "--yes",
        repo_flag[0],
        repo_flag[1],
    ]);
    assert_ne!(code, Some(0), "deleting the default column must be refused");
    assert!(
        err.contains("default column"),
        "and the refusal should explain why rather than relay a bare 500: {err}"
    );

    // A non-default column deletes normally.
    run(&["project", "column", "delete", "Ops", "Done", "--yes"]);
    let json = run(&["project", "view", "Ops", "--json", BOARD]);
    assert!(!json.contains("\"Done\""), "the column should be gone:\n{json}");

    // Closing must not make a board unreachable -- the rule `fjo milestone` set.
    run(&["project", "close", "Ops"]);
    let closed = run(&["project", "list", "-s", "closed"]);
    assert!(closed.contains("Ops"), "a closed board should still be listed:\n{closed}");
    let open = run(&["project", "list"]);
    assert!(!open.contains("Ops"), "and not among the open ones:\n{open}");

    run(&["project", "reopen", "Ops"]);
    let open = run(&["project", "list"]);
    assert!(open.contains("Ops"), "reopening should bring it back:\n{open}");
}

/// `--dry-run` covers the web session as well as the API: board writes are printed, not sent, and
/// the boards are what they were. Read back without the flag, because a dry run that sent the
/// write and exited 0 would pass everything else here.
#[test]
fn a_dry_run_withholds_the_writes_of_the_web_session() {
    let inst = instance_or_skip!();
    let Some(pass) = password_or_skip(inst) else { return };
    let repo = TestRepo::create_initialized(inst, "webdry");
    enable_projects(&repo);
    let s = Session::login(inst, "webdry", pass);
    let slug = repo.slug();
    let run = |args: &[&str]| {
        let mut full = args.to_vec();
        full.extend_from_slice(&["-R", &slug]);
        let (code, out, err) = s.run(&full);
        assert_eq!(code, Some(0), "`fjo {}` failed\nstdout: {out}\nstderr: {err}", args.join(" "));
        out
    };
    run(&["project", "create", "Kept", "--from-template", "basic-kanban"]);
    let view = ["project", "view", "Kept", "--json", BOARD];
    let before = run(&view);

    let sent = run(&["project", "create", "Never", "--dry-run"]);
    assert!(sent.contains("Dry run: would send POST") && sent.contains("title=Never"), "{sent}");
    for args in [
        &["project", "delete", "Kept", "--yes", "--dry-run"][..],
        &["project", "close", "Kept", "--dry-run"],
        &["project", "column", "add", "Kept", "Extra", "--dry-run"],
        &["project", "column", "edit", "Kept", "Done", "--title", "Finished", "--dry-run"],
        &["project", "column", "delete", "Kept", "Done", "--yes", "--dry-run"],
    ] {
        let out = run(args);
        assert!(out.starts_with("Dry run: would send "), "{args:?}: {out}");
    }

    assert_eq!(run(&view), before, "a dry run changed the board");
    let boards = run(&["project", "list", "-s", "all", "--json", "title,closed"]);
    let boards: serde_json::Value = serde_json::from_str(&boards).expect("JSON");
    assert_eq!(boards, serde_json::json!([{"title": "Kept", "closed": false}]));
}

/// The index shows 20 boards a page and draws no pager for the rest, because Forgejo builds the
/// pager from the length of the page it is showing. A twenty-first board must still be listed,
/// found by title, and reachable with `--page`.
#[test]
fn boards_past_the_first_page_of_the_index_are_listed_and_found() {
    let inst = instance_or_skip!();
    let Some(pass) = password_or_skip(inst) else { return };
    let repo = TestRepo::create_initialized(inst, "manyboards");
    enable_projects(&repo);
    let s = Session::login(inst, "manyboards", pass);
    let slug = repo.slug();
    let run = |args: &[&str]| {
        let mut full = args.to_vec();
        full.extend_from_slice(&["-R", &slug]);
        let (code, out, err) = s.run(&full);
        assert_eq!(code, Some(0), "`fjo {}` failed\nstdout: {out}\nstderr: {err}", args.join(" "));
        out
    };
    let titles = |args: &[&str]| -> Vec<String> {
        let mut full = vec!["project", "list"];
        full.extend_from_slice(args);
        full.extend_from_slice(&["--jq", ".[].title"]);
        run(&full).lines().map(str::to_owned).collect()
    };
    for n in 1..=21 {
        run(&["project", "create", &format!("Board {n}")]);
    }

    let all = titles(&[]);
    let distinct: std::collections::BTreeSet<&String> = all.iter().collect();
    assert_eq!((all.len(), distinct.len()), (21, 21), "{all:?}");
    assert_eq!(titles(&["--limit", "20", "--page", "2"]), all[20..], "page 2 is what is left");
    // The one the first page of the index leaves out.
    run(&["project", "view", &all[20]]);
}

/// A session survives a round trip through `export` and `import`, which is the CI story.
///
/// The interesting assertion is the last one: the imported session must actually *work*, not
/// merely be stored. An export that produced something `import` accepts but Forgejo does not is
/// the failure this is for.
#[test]
fn a_session_can_be_exported_and_imported_on_another_machine() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["auth export", "auth import", "auth status"]);
    let Some(pass) = password_or_skip(inst) else { return };

    let repo = TestRepo::create_initialized(inst, "transfer");
    let from = Session::login(inst, "transfer-from", pass);

    // stdout is piped here, so the terminal guard does not fire and --force is not needed.
    let (code, doc, err) = from.run(&["auth", "export", "--web"]);
    assert_eq!(code, Some(0), "export failed: {err}");
    assert!(doc.contains("web-session"), "export should emit a session document: {doc}");
    assert!(
        err.to_lowercase().contains("full-account"),
        "the warning belongs on stderr, where it cannot corrupt the pipe: {err}"
    );

    // A second machine: its own config directory, and no sign-in of its own.
    let to = Session::fresh("transfer-to");
    let (code, _, err) = to.run_stdin(
        &["auth", "login", "--host", &inst.base_url, "--login", &inst.user, "--with-token"],
        Some(&inst.token),
    );
    assert_eq!(code, Some(0), "seeding the host entry failed: {err}");

    let (code, out, err) = to.run_stdin(&["auth", "import", "--web"], Some(doc.trim()));
    assert_eq!(code, Some(0), "import failed\nstdout: {out}\nstderr: {err}");

    // It is reported...
    let (_, status, _) = to.run(&["auth", "status"]);
    assert!(status.contains("Web session:"), "auth status should report it:\n{status}");
    assert!(!status.contains("Web session: none"), "and not as absent:\n{status}");

    // ...and, the part that matters, it authenticates a private repo.
    let (code, out, err) = to.run(&["web", "GET", &format!("{}/projects", repo.slug()), "-i"]);
    assert_eq!(code, Some(0), "the imported session should work\nstdout: {out}\nstderr: {err}");
    assert!(out.contains("200"), "expected the board page:\n{out}");
}
