//! Every list honours `--limit`, `--page` and `--paginate`, whatever the server's page size.
//!
//! Each leaf in `policy::PAGED` has a [`List`]: a command line and the collection it reads. The
//! server here holds [`TOTAL`] items and never answers more than [`SERVER_PAGE`] at once, so a list
//! that stops after one response, or that sends `--limit` as a page size and believes the answer,
//! comes back short. [`every_read_is_a_list_or_says_why_not`] is what makes that exhaustive: a new
//! read-only command fails there until it is in `PAGED` or in [`NOT_LISTS`].

use std::sync::Arc;

use forgejo_core::http::transport::Canned;
use forgejo_core::http::{FakeTransport, Method};

use super::{checkout, porcelain_leaves};
use crate::cli::{Cmd, Parsed};
use crate::cmd::policy::{PAGED, READ_ONLY};
use crate::runtime::testing::{self, Seam};

/// How many items the collection holds.
const TOTAL: usize = 7;
/// The most the server answers at once.
const SERVER_PAGE: usize = 2;
/// The most it says it answers at once. Not the same, because some of Forgejo's endpoints have a
/// page size of their own (wiki revisions go by `[git] COMMITS_RANGE_SIZE`): a page shorter than
/// this one is not the last.
const ADVERTISED_PAGE: usize = 3;

/// Read-only leaves that show one thing, or a fixed summary, and so have no pages.
const NOT_LISTS: &[(&str, &str)] = &[
    ("admin quota group view", "one group"),
    ("admin quota rule view", "one rule"),
    ("admin user view", "one account"),
    ("auth export", "one block of settings"),
    ("auth status", "every configured host, always"),
    ("auth token", "one token"),
    ("branch protection view", "one rule"),
    ("branch view", "one branch"),
    ("ci", "a summary of one commit"),
    ("ci logs", "one log"),
    ("ci status", "a summary of one commit"),
    ("ci watch", "a summary of one commit"),
    ("doctor", "every check, always"),
    ("commit compare", "one comparison; a cut list would say HEAD has less than it has"),
    ("commit diff", "one diff"),
    ("commit pr", "one pull request"),
    ("commit status", "every check of one commit; a cut list would hide a failure"),
    ("commit note view", "one note"),
    ("commit view", "one commit"),
    ("completion", "one script"),
    ("config get", "one value"),
    ("config path", "where two files are"),
    ("deploy-key view", "one key"),
    ("git-hook delete", "always fails"),
    ("git-hook view", "one hook"),
    ("help", "a page of text"),
    ("issue template view", "one template"),
    ("issue view", "one issue"),
    ("label export", "a whole file; a cut one would import as all there is"),
    ("man", "a page of text"),
    ("milestone view", "one milestone"),
    ("mirror status", "a summary of one repository"),
    ("nodeinfo", "one document"),
    ("nodeinfo limits", "one document"),
    ("notification view", "one thread"),
    ("notification watch", "a stream, until it is stopped"),
    ("org view", "one organization"),
    ("package view", "one package"),
    ("pr checks", "every check of one commit; a cut list would hide a failure"),
    ("pr diff", "one diff"),
    ("pr review view", "one review"),
    ("pr status", "a summary for one person"),
    ("pr threads", "every thread of one pull request"),
    ("pr view", "one pull request"),
    ("project view", "one board"),
    ("quota groups view", "one group"),
    ("quota rules view", "one rule"),
    ("quota status", "one summary"),
    ("release view", "one release"),
    ("repo gitignore view", "one template"),
    ("repo label-set view", "the labels of one set, which the server sends whole"),
    ("repo license view", "one license"),
    ("repo view", "one repository"),
    ("run logs", "one log"),
    ("run view", "one run"),
    ("run watch", "one run"),
    ("runner view", "one runner"),
    ("schema", "the shapes of one command"),
    ("search code", "always fails: the API has no code search"),
    ("secret get", "always fails"),
    ("status", "a summary for one person"),
    ("stopwatch status", "the running stopwatches, at most a few"),
    ("tag view", "one tag"),
    ("team view", "one team"),
    ("transfer status", "one repository"),
    ("user gpg-key token", "one token"),
    ("user gpg-key view", "one key"),
    ("user ssh-key view", "one key"),
    ("user view", "one account"),
    ("variable get", "one variable"),
    ("webhook view", "one webhook"),
    ("wiki view", "one page"),
    ("workflow view", "one workflow"),
];

/// Lists of what is on this machine, with no server to page through. `tests/globals.rs` runs them.
const LOCAL: &[&str] = &["alias list", "config list"];

/// How the server serves a collection.
#[derive(Clone, Copy)]
enum Serves {
    /// `[…]`, a page at a time, with `X-Total-Count`.
    Pages,
    /// `{"<key>": […]}`, a page at a time, with nothing that says how many there are.
    Envelope(&'static str),
    /// The same, with the number of items under the second key.
    Counted(&'static str, &'static str),
    /// Everything at once, ignoring `page` and `limit`.
    Whole,
    /// A web page of project cards.
    Cards,
}

/// One list.
struct List {
    argv: &'static [&'static str],
    path: &'static str,
    serves: Serves,
    /// One item; `#` is its number, from 1.
    item: &'static str,
    /// What `--jq '.[] | …'` reads to tell the items apart. Must yield something ending in the
    /// item's number.
    key: &'static str,
    /// Other reads the command makes first.
    reads: &'static [(&'static str, &'static str)],
}

const fn list(argv: &'static [&'static str], path: &'static str, item: &'static str) -> List {
    List { argv, path, serves: Serves::Pages, item, key: ".id", reads: &[] }
}

impl List {
    const fn serves(self, serves: Serves) -> Self {
        Self { serves, ..self }
    }
    const fn key(self, key: &'static str) -> Self {
        Self { key, ..self }
    }
    const fn reads(self, reads: &'static [(&'static str, &'static str)]) -> Self {
        Self { reads, ..self }
    }
}

const ID: &str = r#"{"id":#}"#;
const NAMED: &str = r#"{"id":#,"name":"n#"}"#;
const EMAIL: &str = r#"{"email":"u@x#"}"#;
const LOGIN: &str = r#"{"id":#,"login":"u#"}"#;
const REPO: &str = r#"{"id":#,"name":"r#","full_name":"o/r#","owner":{"id":1,"login":"o"}}"#;
const ISSUE: &str = r#"{"id":#,"number":#,"title":"t#","state":"open"}"#;
const PULL: &[(&str, &str)] = &[(
    "/api/v1/repos/o/r/pulls/4",
    r#"{"number":4,"title":"t","state":"open","head":{"ref":"f"},"base":{"ref":"main"}}"#,
)];
/// The branch the test's checkout is on, which a list of its commits starts from.
const FEATURE: (&str, &str) = (
    "/api/v1/repos/o/r/branches/feature",
    r#"{"name":"feature","commit":{"id":"f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed"}}"#,
);
const WORKFLOWS: &[(&str, &str)] = &[
    ("/api/v1/repos/o/r/raw/.forgejo/workflows/w1.yml", "on: push"),
    ("/api/v1/repos/o/r/raw/.forgejo/workflows/w2.yml", "on: push"),
    ("/api/v1/repos/o/r/raw/.forgejo/workflows/w3.yml", "on: push"),
    ("/api/v1/repos/o/r/raw/.forgejo/workflows/w4.yml", "on: push"),
    ("/api/v1/repos/o/r/raw/.forgejo/workflows/w5.yml", "on: push"),
    ("/api/v1/repos/o/r/raw/.forgejo/workflows/w6.yml", "on: push"),
    ("/api/v1/repos/o/r/raw/.forgejo/workflows/w7.yml", "on: push"),
];
const ME: (&str, &str) = ("/api/v1/user", r#"{"id":1,"login":"me"}"#);
const TEAMS: (&str, &str) = ("/api/v1/orgs/acme/teams", r#"[{"id":5,"name":"core"}]"#);

const LISTS: &[List] = &[
    list(
        &["activity", "ann"],
        "/api/v1/users/ann/activities/feeds",
        r#"{"id":#,"op_type":"star_repo"}"#,
    ),
    list(&["admin", "adopt", "list"], "/api/v1/admin/unadopted", r##""o/r#""##).key("."),
    list(&["admin", "cron", "list"], "/api/v1/admin/cron", r#"{"name":"n#"}"#).key(".name"),
    list(
        &["admin", "email", "search"],
        "/api/v1/admin/emails",
        r#"{"email":"e#","username":"u#"}"#,
    )
    .key(".email"),
    list(&["admin", "org", "list"], "/api/v1/admin/orgs", ID),
    list(&["admin", "quota", "group", "list"], "/api/v1/admin/quota/groups", r#"{"name":"g#"}"#)
        .key(".name")
        .serves(Serves::Whole),
    list(&["admin", "quota", "group", "users", "g"], "/api/v1/admin/quota/groups/g/users", LOGIN)
        .serves(Serves::Whole),
    list(&["admin", "quota", "rule", "list"], "/api/v1/admin/quota/rules", r#"{"name":"g#"}"#)
        .key(".name")
        .serves(Serves::Whole),
    list(&["admin", "repo", "list"], "/api/v1/repos/search", REPO).serves(Serves::Envelope("data")),
    list(&["admin", "runner", "list"], "/api/v1/admin/actions/runners", NAMED),
    list(&["admin", "user", "email", "list", "u"], "/api/v1/admin/users/u/emails", EMAIL)
        .key(".email")
        .serves(Serves::Whole),
    list(&["admin", "user", "key", "list", "u"], "/api/v1/users/u/keys", ID),
    list(&["admin", "user", "list"], "/api/v1/admin/users", LOGIN),
    list(&["admin", "user", "token", "list", "u"], "/api/v1/admin/users/u/tokens", NAMED),
    list(&["block", "list"], "/api/v1/user/list_blocked", r#"{"block_id":#}"#).key(".block_id"),
    list(&["branch", "list"], "/api/v1/repos/o/r/branches", r#"{"name":"b#"}"#).key(".name"),
    list(
        &["branch", "protection", "list"],
        "/api/v1/repos/o/r/branch_protections",
        r#"{"rule_name":"b#"}"#,
    )
    .serves(Serves::Whole)
    .key(".rule_name"),
    list(&["commit", "list"], "/api/v1/repos/o/r/commits", r#"{"sha":"c#"}"#)
        .key(".sha")
        .reads(&[FEATURE]),
    list(
        &["deploy-key", "list"],
        "/api/v1/repos/o/r/keys",
        r#"{"id":#,"title":"t#","key":"k","fingerprint":"f"}"#,
    ),
    list(&["git-hook", "list"], "/api/v1/repos/o/r/hooks/git", r#"{"name":"h#"}"#)
        .key(".name")
        .serves(Serves::Whole),
    list(&["issue", "attachment", "list", "4"], "/api/v1/repos/o/r/issues/4/assets", NAMED)
        .serves(Serves::Whole),
    list(&["issue", "depends", "list", "4"], "/api/v1/repos/o/r/issues/4/dependencies", ISSUE)
        .key(".number")
        .reads(&[("/api/v1/repos/o/r/issues/4/blocks", "[]")]),
    list(&["issue", "list"], "/api/v1/repos/o/r/issues", ISSUE),
    list(&["issue", "template", "list"], "/api/v1/repos/o/r/issue_templates", r#"{"name":"t#"}"#)
        .key(".name")
        .serves(Serves::Whole)
        .reads(&[
            ("/api/v1/repos/o/r/issue_config", "{}"),
            ("/api/v1/repos/o/r/issue_config/validate", "{}"),
        ]),
    list(
        &["issue", "timeline", "4"],
        "/api/v1/repos/o/r/issues/4/timeline",
        r#"{"id":#,"type":"pin"}"#,
    )
    .serves(Serves::Whole),
    list(&["label", "list"], "/api/v1/repos/o/r/labels", r#"{"id":#,"name":"n#","color":"fff"}"#),
    list(
        &["milestone", "issues", "m"],
        "/api/v1/repos/o/r/issues",
        r#"{"id":#,"number":#,"title":"t#","state":"open","milestone":{"id":3}}"#,
    )
    .reads(&[("/api/v1/repos/o/r/milestones", r#"[{"id":3,"title":"m"}]"#)]),
    list(&["milestone", "list"], "/api/v1/repos/o/r/milestones", r#"{"id":#,"title":"t#"}"#),
    list(
        &["mirror", "list"],
        "/api/v1/repos/o/r/push_mirrors",
        r#"{"remote_name":"m#","remote_address":"https://x.test/a"}"#,
    )
    .key(".remote_name"),
    list(&["notification", "list"], "/api/v1/notifications", ID),
    list(&["org", "list"], "/api/v1/user/orgs", ID),
    list(&["org", "member", "list", "acme"], "/api/v1/orgs/acme/members", LOGIN),
    list(
        &["package", "files", "p", "1.0", "--type", "generic", "--owner", "o"],
        "/api/v1/packages/o/generic/p/1.0/files",
        NAMED,
    )
    .reads(&[(
        "/api/v1/packages/o/generic/p/1.0",
        r#"{"id":1,"name":"p","version":"1.0","type":"generic"}"#,
    )])
    .serves(Serves::Whole),
    list(
        &["package", "list", "o"],
        "/api/v1/packages/o",
        r#"{"id":#,"name":"p#","version":"1","type":"generic"}"#,
    ),
    list(
        &["package", "versions", "p", "--owner", "o"],
        "/api/v1/packages/o",
        r#"{"id":#,"name":"p","version":"1.#","type":"generic"}"#,
    ),
    list(&["pr", "attachment", "list", "4"], "/api/v1/repos/o/r/issues/4/assets", NAMED)
        .reads(PULL)
        .serves(Serves::Whole),
    list(&["pr", "files", "4"], "/api/v1/repos/o/r/pulls/4/files", r#"{"filename":"f#"}"#)
        .key(".filename")
        .reads(PULL),
    list(&["pr", "list"], "/api/v1/repos/o/r/pulls", ISSUE),
    list(
        &["pr", "review", "list", "4"],
        "/api/v1/repos/o/r/pulls/4/reviews",
        r#"{"id":#,"state":"COMMENT"}"#,
    )
    .reads(PULL),
    list(
        &["pr", "timeline", "4"],
        "/api/v1/repos/o/r/issues/4/timeline",
        r#"{"id":#,"type":"pin"}"#,
    )
    .reads(PULL)
    .serves(Serves::Whole),
    list(&["project", "list"], "/o/r/projects", "").serves(Serves::Cards),
    list(&["quota", "groups", "list", "--all"], "/api/v1/admin/quota/groups", r#"{"name":"g#"}"#)
        .key(".name")
        .serves(Serves::Whole),
    list(&["quota", "groups", "users", "g"], "/api/v1/admin/quota/groups/g/users", LOGIN)
        .serves(Serves::Whole),
    list(&["quota", "rules", "list", "--all"], "/api/v1/admin/quota/rules", r#"{"name":"g#"}"#)
        .key(".name")
        .serves(Serves::Whole),
    list(
        &["reaction", "list", "--issue", "4"],
        "/api/v1/repos/o/r/issues/4/reactions",
        r#"{"content":"c#"}"#,
    )
    .key(".content"),
    list(
        &["reaction", "list", "--comment", "4"],
        "/api/v1/repos/o/r/issues/comments/4/reactions",
        r#"{"content":"c#"}"#,
    )
    .key(".content")
    .serves(Serves::Whole),
    list(&["release", "list"], "/api/v1/repos/o/r/releases", r#"{"id":#,"tag_name":"v#"}"#),
    list(
        &["repo", "activity", "o/r"],
        "/api/v1/repos/o/r/activities/feeds",
        r#"{"id":#,"op_type":"star_repo"}"#,
    ),
    list(&["repo", "flag", "list"], "/api/v1/repos/o/r/flags", r##""g#""##)
        .key(".name")
        .serves(Serves::Whole),
    list(&["repo", "gitignore", "list"], "/api/v1/gitignore/templates", r##""g#""##)
        .key(".name")
        .serves(Serves::Whole),
    list(&["repo", "label-set", "list"], "/api/v1/label/templates", r##""g#""##)
        .key(".name")
        .serves(Serves::Whole),
    list(&["repo", "license", "list"], "/api/v1/licenses", r#"{"key":"l#","name":"L"}"#)
        .key(".key")
        .serves(Serves::Whole),
    list(&["repo", "list"], "/api/v1/user/repos", REPO),
    list(&["run", "artifacts"], "/api/v1/repos/o/r/actions/artifacts", NAMED),
    list(&["run", "jobs", "9"], "/api/v1/repos/o/r/actions/runs/9/jobs", NAMED)
        .reads(&[("/api/v1/repos/o/r/actions/runs/9", r#"{"id":9,"status":"success"}"#)])
        .serves(Serves::Whole),
    list(&["run", "list"], "/api/v1/repos/o/r/actions/runs", r#"{"id":#,"status":"success"}"#)
        .serves(Serves::Counted("workflow_runs", "total_count")),
    list(&["run", "runners"], "/api/v1/repos/o/r/actions/runners", NAMED),
    list(&["runner", "list"], "/api/v1/repos/o/r/actions/runners", NAMED),
    list(&["search", "issues", "x"], "/api/v1/repos/issues/search", ISSUE),
    list(&["search", "prs", "x"], "/api/v1/repos/issues/search", ISSUE),
    list(&["search", "repos", "x"], "/api/v1/repos/search", REPO).serves(Serves::Envelope("data")),
    list(
        &["search", "topics", "x"],
        "/api/v1/topics/search",
        r#"{"id":#,"topic_name":"t#","repo_count":1}"#,
    )
    .serves(Serves::Envelope("topics")),
    list(&["search", "users", "x"], "/api/v1/users/search", LOGIN).serves(Serves::Envelope("data")),
    list(&["secret", "list"], "/api/v1/repos/o/r/actions/secrets", r#"{"name":"S#"}"#).key(".name"),
    list(&["tag", "list"], "/api/v1/repos/o/r/tags", r#"{"name":"t#"}"#).key(".name"),
    list(
        &["tag", "protection", "list"],
        "/api/v1/repos/o/r/tag_protections",
        r#"{"id":#,"name_pattern":"t#"}"#,
    )
    .serves(Serves::Whole),
    list(&["team", "list", "acme"], "/api/v1/orgs/acme/teams", NAMED),
    list(&["team", "member", "list", "acme", "core"], "/api/v1/teams/5/members", LOGIN)
        .reads(&[TEAMS]),
    list(&["team", "repo", "list", "acme", "core"], "/api/v1/teams/5/repos", REPO).reads(&[TEAMS]),
    list(&["times", "list", "4"], "/api/v1/repos/o/r/issues/4/times", r#"{"id":#,"time":60}"#),
    list(&["topic", "list"], "/api/v1/repos/o/r/topics", r##""t#""##)
        .key(".[]")
        .serves(Serves::Envelope("topics")),
    list(&["user", "email", "list"], "/api/v1/user/emails", EMAIL)
        .key(".email")
        .serves(Serves::Whole),
    list(&["user", "gpg-key", "list"], "/api/v1/user/gpg_keys", ID),
    list(&["user", "list"], "/api/v1/users/search", LOGIN).serves(Serves::Envelope("data")),
    list(&["user", "ssh-key", "list"], "/api/v1/user/keys", ID),
    list(&["user", "stars"], "/api/v1/user/starred", REPO),
    list(&["user", "token", "list"], "/api/v1/users/me/tokens", NAMED).reads(&[ME]),
    list(&["user", "watches"], "/api/v1/user/subscriptions", REPO),
    list(
        &["variable", "list"],
        "/api/v1/repos/o/r/actions/variables",
        r#"{"name":"V#","data":"x"}"#,
    )
    .key(".name"),
    list(&["webhook", "list"], "/api/v1/repos/o/r/hooks", r#"{"id":#,"type":"forgejo"}"#),
    list(&["wiki", "list"], "/api/v1/repos/o/r/wiki/pages", r#"{"title":"p#"}"#).key(".title"),
    list(&["wiki", "revisions", "P"], "/api/v1/repos/o/r/wiki/revisions/P", r#"{"sha":"s#"}"#)
        .key(".sha")
        .serves(Serves::Counted("commits", "count")),
    list(
        &["workflow", "list"],
        "/api/v1/repos/o/r/contents/.forgejo/workflows",
        r#"{"name":"w#.yml","path":".forgejo/workflows/w#.yml","type":"file"}"#,
    )
    .key(r#".name | rtrimstr(".yml")"#)
    .reads(WORKFLOWS)
    .serves(Serves::Whole),
];

/// The items `from..=to`.
fn items(l: &List, from: usize, to: usize) -> Vec<String> {
    (from..=to).map(|n| l.item.replace('#', &n.to_string())).collect()
}

fn server(l: &'static List) -> FakeTransport {
    let mut fake = FakeTransport::new()
        .fallback(Canned::json(404, r#"{"message":"no route in this test"}"#))
        .on(
            Method::GET,
            "/api/v1/settings/api",
            Canned::json(
                200,
                format!(
                    r#"{{"max_response_items":{ADVERTISED_PAGE},"default_paging_num":{SERVER_PAGE}}}"#
                ),
            ),
        );
    for (path, body) in l.reads {
        fake =
            fake.on(Method::GET, path, Canned::json(200, *body).with_header("x-total-count", "1"));
    }
    fake.on_fn(Method::GET, l.path, move |call| {
        let number = |name| call.query_param(name).and_then(|v| v.parse::<usize>().ok());
        let page = number("page").unwrap_or(1).max(1);
        let size = number("limit").unwrap_or(SERVER_PAGE).clamp(1, SERVER_PAGE);
        let (from, to) = ((page - 1) * size + 1, (page * size).min(TOTAL));
        match l.serves {
            Serves::Pages => Canned::json(200, format!("[{}]", items(l, from, to).join(",")))
                .with_header("x-total-count", TOTAL.to_string()),
            Serves::Envelope(key) => {
                Canned::json(200, format!(r#"{{"{key}":[{}]}}"#, items(l, from, to).join(",")))
            }
            Serves::Counted(key, count) => Canned::json(
                200,
                format!(r#"{{"{count}":{TOTAL},"{key}":[{}]}}"#, items(l, from, to).join(",")),
            ),
            Serves::Whole => Canned::json(200, format!("[{}]", items(l, 1, TOTAL).join(","))),
            Serves::Cards => {
                let cards: String = (from..=to)
                    .map(|n| {
                        format!(
                            r#"<li class="milestone-card"><a class="muted tw-break-anywhere" href="/o/r/projects/{n}">B{n}</a></li>"#
                        )
                    })
                    .collect();
                Canned::html(200, format!(r#"<div class="milestone-list">{cards}</div>"#))
            }
        }
    })
}

/// Run `l` with `flags` and return the number each printed item ends in.
fn shown(l: &'static List, flags: &[&str]) -> Result<Vec<usize>, String> {
    let fake = Arc::new(server(l));
    testing::install(Seam { transport: fake.clone(), git: checkout });
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let file = dir.path().join("out");
    let jq = format!(".[] | {}", l.key);
    let mut argv: Vec<std::ffi::OsString> = vec!["fjo".into()];
    argv.extend(l.argv.iter().map(Into::into));
    argv.extend(["--jq".into(), jq.into(), "--output".into(), file.clone().into()]);
    argv.extend(flags.iter().map(Into::into));
    let parsed = Parsed::from_argv(&argv).map_err(|e| format!("does not parse: {e:?}"))?;
    let mut globals = parsed.globals();
    let result =
        crate::cli::start(&mut globals, &parsed.leaf_path(), parsed.leaf()).and_then(|()| {
            match &parsed.cli.command {
                Cmd::Porcelain(p) => p.run(&globals),
                Cmd::Api(_) | Cmd::Web(_) | Cmd::Raw { .. } => Ok(()),
            }
        });
    testing::clear();
    crate::session::begin(&crate::global::GlobalOpts::default());
    result.map_err(|e| {
        let asked: Vec<String> = fake.calls().into_iter().map(|c| c.url).collect();
        format!("{e:?}\n    asked {asked:?}")
    })?;
    let out = std::fs::read_to_string(&file).map_err(|e| e.to_string())?;
    out.lines()
        .map(|line| {
            let digits = line.trim_start_matches(|c: char| !c.is_ascii_digit());
            digits.parse().map_err(|_| format!("printed {line:?}"))
        })
        .collect()
}

/// Bug this prevents: `webhook list -L 100` printing one server page of 50, `user list
/// --paginate` stopping after the first response, and a new list doing either.
#[test]
fn every_list_shows_exactly_the_items_it_was_asked_for() {
    let mut problems = Vec::new();
    for l in LISTS {
        for (flags, want) in [
            (&["-L", "5"][..], 1..=5),
            (&["--paginate"][..], 1..=TOTAL),
            (&["--paginate", "--limit", "3"][..], 1..=3),
            (&["--page", "2", "--limit", "3"][..], 4..=6),
            (&["--page", "3", "--limit", "3"][..], 7..=7),
        ] {
            let got = shown(l, flags);
            if got.as_ref().ok() != Some(&want.clone().collect()) {
                problems.push(format!(
                    "fjo {} {}: wanted {want:?}, got {got:?}",
                    l.argv.join(" "),
                    flags.join(" ")
                ));
            }
        }
    }
    assert!(problems.is_empty(), "{} problem(s):\n{}", problems.len(), problems.join("\n"));
}

/// Every leaf `PAGED` promises `--page` for is run above, or by `tests/globals.rs`.
#[test]
fn every_paged_leaf_has_a_list() {
    let run: Vec<String> = LISTS
        .iter()
        .map(|l| super::parse(l.argv).leaf_path())
        .chain(LOCAL.iter().map(|l| (*l).to_owned()))
        .collect();
    let missing: Vec<_> = PAGED.iter().filter(|p| !run.iter().any(|r| r == *p)).collect();
    assert!(missing.is_empty(), "add a List for: {missing:?}");
    let refused: Vec<_> = run.iter().filter(|r| !PAGED.contains(&r.as_str())).collect();
    assert!(refused.is_empty(), "add to policy::PAGED: {refused:?}");
}

/// Bug this prevents: a new list that forgets `--page`, `--paginate` or `-L`, and so quietly shows
/// part of a collection.
#[test]
fn every_read_is_a_list_or_says_why_not() {
    let mut problems = Vec::new();
    for read in READ_ONLY {
        let leaf = read.leaf;
        match (PAGED.contains(&leaf), NOT_LISTS.iter().any(|(l, _)| *l == leaf)) {
            (true, false) | (false, true) => {}
            (true, true) => problems.push(format!("{leaf} is in both PAGED and NOT_LISTS")),
            (false, false) => problems.push(format!("{leaf}: add it to PAGED or NOT_LISTS")),
        }
    }
    let leaves = porcelain_leaves();
    for leaf in PAGED.iter().chain(NOT_LISTS.iter().map(|(l, _)| l)) {
        if !leaves.iter().any(|l| l == leaf) {
            problems.push(format!("{leaf} is not a command"));
        }
        if !READ_ONLY.iter().any(|r| r.leaf == *leaf) {
            problems.push(format!("{leaf} is not in READ_ONLY"));
        }
    }
    // The name alone says it is one.
    for leaf in leaves.iter().filter(|l| l.ends_with(" list")) {
        if !PAGED.contains(&leaf.as_str()) {
            problems.push(format!("{leaf} is a list but is not in PAGED"));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// Every list's command line, with the reads it makes first.
pub(super) fn lines()
-> impl Iterator<Item = (&'static [&'static str], &'static [(&'static str, &'static str)])> {
    LISTS.iter().map(|l| (l.argv, l.reads))
}
