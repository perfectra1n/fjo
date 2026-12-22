//! A command that deletes or renames something by its name takes the exact name. Forgejo keeps
//! `bug` and `Bug` apart, so a command typed twice, or a rename run again, would otherwise take the
//! one that differs only in case.

use std::sync::Arc;

use forgejo_core::http::transport::Canned;

use super::dry_run_tests::porcelain_leaves;
use crate::cmd::support::testing as t;

/// The page that lists the boards of `o/r`: one, `Old`.
const BOARDS: &str = r#"<div class="milestone-list"><li class="milestone-card">
    <a class="muted tw-break-anywhere" href="/o/r/projects/4">Old</a>
    <a class="link-action" href data-url="/o/r/projects/4/close">x</a></li></div>"#;

/// A leaf with arguments that name `old`, where all there is is `Old`: the route that lists it, and
/// its answer.
type Case = (&'static str, &'static [&'static str], &'static str, &'static str);

const NAMED: &str = r#"[{"id":4,"name":"Old"}]"#;
const TITLED: &str = r#"[{"id":4,"title":"Old","state":"open"}]"#;
const RELEASE: &str = r#"{"id":5,"tag_name":"v1","assets":[{"id":4,"name":"Old"}]}"#;

const TAKES_THE_EXACT_NAME: &[Case] = &[
    ("label edit", &["old", "--name", "new"], "/api/v1/repos/o/r/labels", NAMED),
    ("label delete", &["old", "--yes"], "/api/v1/repos/o/r/labels", NAMED),
    ("label delete", &["old", "--yes", "--org", "acme"], "/api/v1/orgs/acme/labels", NAMED),
    ("milestone edit", &["old", "--title", "new"], "/api/v1/repos/o/r/milestones", TITLED),
    ("milestone delete", &["old", "--yes"], "/api/v1/repos/o/r/milestones", TITLED),
    ("project edit", &["old", "--title", "new"], "/o/r/projects", BOARDS),
    ("project delete", &["old", "--yes"], "/o/r/projects", BOARDS),
    (
        "release edit-asset",
        &["v1", "old", "--name", "new"],
        "/api/v1/repos/o/r/releases/tags/v1",
        RELEASE,
    ),
    (
        "release delete-asset",
        &["v1", "old", "--yes"],
        "/api/v1/repos/o/r/releases/tags/v1",
        RELEASE,
    ),
    (
        "issue attachment edit",
        &["7", "old", "--name", "new"],
        "/api/v1/repos/o/r/issues/7/assets",
        NAMED,
    ),
    ("issue attachment delete", &["7", "old", "--yes"], "/api/v1/repos/o/r/issues/7/assets", NAMED),
    ("pr attachment edit", &["7", "old", "--name", "new"], PR_FILES, NAMED),
    ("pr attachment delete", &["7", "old", "--yes"], PR_FILES, NAMED),
    ("runner delete", &["old", "--yes"], "/api/v1/repos/o/r/actions/runners", NAMED),
    ("runner delete", &["old", "--yes", "--user"], "/api/v1/user/actions/runners", NAMED),
    ("admin runner delete", &["old", "--yes"], "/api/v1/admin/actions/runners", NAMED),
    ("admin user token delete", &["ada", "old", "--yes"], "/api/v1/admin/users/ada/tokens", NAMED),
    (
        "branch unprotect",
        &["old", "--yes"],
        "/api/v1/repos/o/r/branch_protections",
        r#"[{"rule_name":"Old"}]"#,
    ),
    (
        "tag unprotect",
        &["old", "--yes"],
        "/api/v1/repos/o/r/tag_protections",
        r#"[{"id":4,"name_pattern":"Old"}]"#,
    ),
];
const PR_FILES: &str = "/api/v1/repos/o/r/issues/7/assets";

/// How the verb of a command starts that takes something away or changes its name, so that the same
/// command finds something else the next time.
const VERBS: &[&str] =
    &["delete", "edit", "rename", "remove", "un", "logout", "reset", "clean", "cancel", "dismiss"];

/// The others that delete, edit or rename, and what keeps each from taking a twin.
const CANNOT_MISTAKE_A_TWIN: &[(&str, &[&str])] = &[
    (
        "named by a number, or by a list's own id",
        &[
            "admin user key delete",
            "deploy-key delete",
            "issue delete",
            "issue depends remove",
            "issue edit",
            "issue unlock",
            "issue unpin",
            "milestone issue remove",
            "mirror delete",
            "notification unpin",
            "notification unread",
            "pr clean",
            "pr delete",
            "pr edit",
            "pr review delete",
            "pr review dismiss",
            "pr review undismiss",
            "pr unlock",
            "pr unpin",
            "pr unresolve",
            "project card remove",
            "run cancel",
            "run delete",
            "stopwatch cancel",
            "times delete",
            "times reset",
            "user gpg-key delete",
            "user ssh-key delete",
            "webhook delete",
            "webhook edit",
        ],
    ),
    (
        "sent as typed, and Forgejo compares it exactly",
        &[
            "admin quota group delete",
            "admin quota group remove-rule",
            "admin quota rule delete",
            "admin quota rule edit",
            "branch delete",
            "branch rename",
            "commit note remove",
            "quota groups delete",
            "quota groups remove-rule",
            "quota rules delete",
            "quota rules edit",
            "reaction remove",
            "user token delete",
            "wiki delete",
            "wiki edit",
        ],
    ),
    (
        "Forgejo keeps no two of these names that differ only in case",
        &[
            "admin adopt delete",
            "admin quota group remove-user",
            "admin user delete",
            "admin user edit",
            "admin user email delete",
            "admin user rename",
            "auth logout",
            "block remove",
            "git-hook delete",
            "git-hook edit",
            "org avatar remove",
            "org delete",
            "org edit",
            "org member remove",
            "org rename",
            "quota groups remove-user",
            "repo avatar remove",
            "repo delete",
            "repo edit",
            "repo rename",
            "repo unarchive",
            "secret delete",
            "team delete",
            "team edit",
            "team member remove",
            "team repo remove",
            "topic remove",
            "user email delete",
            "user unfollow",
            "user unstar",
            "user unwatch",
            "variable delete",
        ],
    ),
    ("a setting of fjo's own", &["config unset"]),
    ("your own account, which the command does not name", &["user avatar remove", "user edit"]),
    (
        "compared exactly by a lookup of its own, with tests of its own",
        &[
            "alias delete",
            "package delete",
            "package unlink",
            "project column delete",
            "project column edit",
            "release delete",
            "release edit",
            "repo flag remove",
            "tag delete",
        ],
    ),
];

/// Bug this prevents: `label delete bug` typed twice deleting `Bug` as well, and the same for a
/// board and a runner.
#[test]
fn what_deletes_or_renames_does_not_take_a_name_that_differs_in_case() {
    for (leaf, args, path, answer) in TAKES_THE_EXACT_NAME {
        let mut argv: Vec<&str> = leaf.split(' ').collect();
        argv.extend(*args);
        let pr = r#"{"id":70,"number":7,"title":"T","state":"open"}"#;
        let mut fake =
            t::on(t::transport(), "GET", "/api/v1/repos/o/r/pulls/7", Canned::json(200, pr));
        fake = t::on_fn(fake, "GET", path, move |call| match (path.starts_with("/o/"), answer) {
            (true, page) if call.query_param("page") == Some("1") => Canned::html(200, *page),
            (true, _) => Canned::html(200, r#"<div class="milestone-list"></div>"#),
            (false, list) if list.starts_with('[') => t::paged(call, list),
            (false, one) => Canned::json(200, *one),
        });
        let fake = Arc::new(fake);
        let e = t::run_argv(&argv, fake.clone(), t::checkout).expect_err(leaf);
        assert_eq!(e.exit_code(), 2, "{argv:?}: {e}");
        assert!(e.to_string().contains(r#"did you mean "Old"?"#), "{argv:?}: {e}");
        let wrote = fake.calls().iter().any(|c| c.method != "GET");
        assert!(!wrote, "{argv:?}: {:?}", t::requests(&fake));
    }
}

/// Bug this prevents: a new command that deletes or renames by name, and nobody asked which of two
/// names that differ in case it takes.
#[test]
fn every_command_that_deletes_or_renames_says_what_it_takes() {
    let settled = |leaf: &str| {
        let exact = TAKES_THE_EXACT_NAME.iter().filter(|(l, ..)| *l == leaf).count().min(1);
        exact + CANNOT_MISTAKE_A_TWIN.iter().filter(|(_, leaves)| leaves.contains(&leaf)).count()
    };
    let leaves: Vec<String> = porcelain_leaves()
        .into_iter()
        .filter(|leaf| {
            let verb = leaf.rsplit(' ').next().unwrap_or_default();
            VERBS.iter().any(|v| verb.starts_with(v))
        })
        .collect();
    let unsettled: Vec<&String> = leaves.iter().filter(|leaf| settled(leaf) != 1).collect();
    assert!(unsettled.is_empty(), "in neither table, or in both: {unsettled:#?}");
    let known = CANNOT_MISTAKE_A_TWIN.iter().flat_map(|(_, leaves)| *leaves);
    let gone: Vec<&&str> = known.filter(|leaf| !leaves.iter().any(|l| l == **leaf)).collect();
    assert!(gone.is_empty(), "no such commands: {gone:?}");
}
