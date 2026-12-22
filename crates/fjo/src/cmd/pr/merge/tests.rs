use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use forgejo_core::context::git::FakeGit;
use forgejo_core::http::FakeTransport;
use forgejo_core::http::transport::Canned;
use forgejo_core::types::CommitSha;
use serde_json::{Value, json};
use support::testing;

use super::*;

fn args(words: &[&str]) -> Args {
    #[derive(clap::Parser)]
    struct Harness {
        #[command(flatten)]
        args: Args,
    }
    <Harness as clap::Parser>::try_parse_from(words)
        .unwrap_or_else(|e| panic!("{words:?}: {e}"))
        .args
}

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const HEAD: &str = "1111111111111111111111111111111111111111";
const PUSHED: &str = "2222222222222222222222222222222222222222";
const PULL: &str = "/api/v1/repos/o/r/pulls/7";
const MERGE: &str = "/api/v1/repos/o/r/pulls/7/merge";

/// Pull request 7 of `o/r`, from `topic` into `main`, open and with `with` put over it.
fn pull(with: Value) -> Value {
    let repo = |name: &str| json!({"full_name": name, "default_branch": "main"});
    let mut pr = json!({
        "number": 7, "title": "Fix it", "state": "open", "mergeable": true,
        "head": {"ref": "topic", "label": "topic", "sha": HEAD, "repo": repo("o/r")},
        "base": {"ref": "main", "label": "main", "repo": repo("o/r")},
    });
    merge_into(&mut pr, with);
    pr
}

fn merge_into(to: &mut Value, with: Value) {
    match (to, with) {
        (Value::Object(to), Value::Object(with)) => {
            for (key, value) in with {
                merge_into(to.entry(key).or_insert(Value::Null), value);
            }
        }
        (to, with) => *to = with,
    }
}

/// The pull request once it is merged and its branch deleted.
fn gone() -> Value {
    pull(json!({"merged": true, "state": "closed", "head": {"ref": "refs/pull/7/head"}}))
}

fn merged() -> Value {
    pull(json!({"merged": true, "state": "closed"}))
}

/// Answers each request with the next of `answers`, and with the last one from then on.
fn in_turn(
    fake: FakeTransport,
    method: &str,
    path: &str,
    answers: Vec<(u16, String)>,
) -> FakeTransport {
    let at = AtomicUsize::new(0);
    testing::on_fn(fake, method, path, move |_| {
        let (status, body) = &answers[at.fetch_add(1, Ordering::SeqCst).min(answers.len() - 1)];
        if body.is_empty() { Canned::new(*status) } else { Canned::json(*status, body.clone()) }
    })
}

/// A server where pull request 7 reads as each of `pulls` in turn and a merge is answered with
/// each of `merges`. `topic` is there, unprotected, and nothing else is open.
fn forge(pulls: &[Value], merges: &[(u16, &str)], more: &[(&str, &str)]) -> Arc<FakeTransport> {
    let pulls = pulls.iter().map(|p| (200, p.to_string())).collect();
    let merges = merges.iter().map(|(status, body)| (*status, (*body).to_owned())).collect();
    let fake = in_turn(testing::transport(), "GET", PULL, pulls);
    let mut fake = in_turn(fake, "POST", MERGE, merges);
    let given = |path: &str| more.iter().any(|(p, _)| *p == path);
    for (path, body) in [("branches/topic", r#"{"name":"topic"}"#), ("pulls", "[]")] {
        if !given(path) {
            let path = format!("/api/v1/repos/o/r/{path}");
            fake = testing::on_fn(fake, "GET", &path, move |c| {
                if body == "[]" { testing::paged(c, body) } else { Canned::json(200, body) }
            });
        }
    }
    for (path, body) in more {
        let body = (*body).to_owned();
        fake = testing::on_fn(fake, "GET", &format!("/api/v1/repos/o/r/{path}"), move |c| {
            if body.starts_with('[') {
                testing::paged(c, &body)
            } else {
                Canned::json(200, body.clone())
            }
        });
    }
    Arc::new(fake)
}

/// `fjo pr merge 7 <flags>`: the exit code, what it wrote to standard error with the error it
/// ended in, and the merge requests it sent.
fn ran(flags: &[&str], fake: &Arc<FakeTransport>) -> (i32, String, Vec<Value>) {
    ran_in(flags, fake, testing::checkout)
}

fn ran_in(
    flags: &[&str],
    fake: &Arc<FakeTransport>,
    git: fn() -> FakeGit,
) -> (i32, String, Vec<Value>) {
    let argv = [&["pr", "merge", "7", "-R", "o/r"], flags].concat();
    let said = testing::run_both(&argv, fake, git);
    let (code, mut text) = (said.result.as_ref().map_or_else(Error::exit_code, |()| 0), said.err);
    if let Err(e) = &said.result {
        text.push_str(&forgejo_core::error::render::render(
            e,
            forgejo_core::error::render::Color::Never,
        ));
    }
    let sent = testing::calls(fake, "POST", MERGE)
        .iter()
        .map(|c| serde_json::from_slice(c.body.as_deref().unwrap_or_default()).expect("json"))
        .collect();
    (code, text, sent)
}

/// Bug this prevents: `--squash` being accepted and ignored, so a repository's history gains a
/// merge commit somebody explicitly asked not to have.
#[test]
fn the_gh_shaped_aliases_all_map_onto_the_style_enum() {
    assert_eq!(style_of(&args(&["fjo", "--squash"])), MergeStyle::Squash);
    assert_eq!(style_of(&args(&["fjo", "--rebase"])), MergeStyle::Rebase);
    assert_eq!(style_of(&args(&["fjo", "--merge"])), MergeStyle::Merge);
    assert_eq!(style_of(&args(&["fjo", "--rebase-merge"])), MergeStyle::RebaseMerge);
    assert_eq!(style_of(&args(&["fjo", "--fast-forward-only"])), MergeStyle::FastForwardOnly);
    // `-s` and the aliases agree, and `-s` wins when it is the one given.
    assert_eq!(style_of(&args(&["fjo", "-s", "squash"])), MergeStyle::Squash);
    assert_eq!(style_of(&args(&["fjo"])), MergeStyle::Merge);
}

/// Two styles at once is a contradiction, and picking one silently would produce a history the
/// user did not ask for.
#[test]
fn two_styles_at_once_are_refused() {
    #[derive(clap::Parser)]
    struct Harness {
        #[command(flatten)]
        args: Args,
    }
    for words in [
        &["fjo", "--squash", "--rebase"][..],
        &["fjo", "--merge", "--squash"][..],
        &["fjo", "-s", "squash", "--rebase"][..],
        &["fjo", "--fast-forward-only", "--merge"][..],
    ] {
        assert!(<Harness as clap::Parser>::try_parse_from(words).is_err(), "{words:?}");
    }
}

/// Every style the API knows must be accepted by `-s`, or a spec bump leaves a value reachable
/// through `fjo raw` and not through here.
#[test]
fn every_style_the_api_knows_is_accepted() {
    for style in MergeStyle::KNOWN {
        assert_eq!(style_of(&args(&["fjo", "-s", style])).as_str(), *style);
    }
    assert!(MergeStyle::KNOWN.contains(&"fast-forward-only"), "the one gh does not have");
}

/// **The headline test of this module.** `tea` answers every refusal with `failed to merge PR,
/// is it still open?`, discarding the actual reason. Forgejo sends that reason in the body of
/// a **405**, so this goes through the real request path — typed client, real classifier —
/// and asserts the server's words reach the rendered error.
///
/// This used to be a unit test of a local helper that read the 405 body itself, because the
/// classifier mapped every 405 to `RouteNotFound`, which has nowhere to put a message. The
/// classifier now splits on the body, so the helper is gone and the property is asserted where
/// it actually has to hold.
#[tokio::test]
async fn a_refused_merge_carries_the_servers_own_reason() {
    let t = Arc::new(testing::on(
        testing::transport(),
        "POST",
        "/api/v1/repos/them/proj/pulls/42/merge",
        Canned::json(405, r#"{"message":"Please rebase your branch onto main first"}"#),
    ));
    let err = testing::api_at(testing::EXAMPLE, t)
        .repo()
        .merge_pull_request("them", "proj", 42, &MergePullRequestOption::default())
        .await
        .expect_err("a 405 is a refusal");

    let rendered =
        forgejo_core::error::render::render(&err, forgejo_core::error::render::Color::Never);
    assert!(rendered.contains("Please rebase your branch onto main first"), "{rendered}");
    // ...and it names what was refused, which `RouteNotFound` could not.
    assert!(rendered.contains("pull request 42"), "{rendered}");
    // Not a usage error: the user typed nothing wrong.
    assert_eq!(err.exit_code(), 1);
    assert!(matches!(err.kind(), ErrorKind::StateConflict { .. }), "{:?}", err.kind());
}

/// The other half of the split, and the reason the 405 arm is not simply "always a refusal":
/// a 405 whose body is an HTML page from a reverse proxy carries no reason to relay, and
/// really does mean this instance has no such route. Reporting it as a merge refusal would
/// invent a cause.
#[tokio::test]
async fn a_405_with_no_message_is_reported_as_a_missing_route() {
    let t = Arc::new(testing::on(
        testing::transport(),
        "POST",
        "/api/v1/repos/them/proj/pulls/42/merge",
        Canned::new(405)
            .with_header("content-type", "text/html")
            .with_body("<html>405 Not Allowed</html>"),
    ));
    let err = testing::api_at(testing::EXAMPLE, t)
        .repo()
        .merge_pull_request("them", "proj", 42, &MergePullRequestOption::default())
        .await
        .expect_err("a 405 is not a success");
    assert!(matches!(err.kind(), ErrorKind::RouteNotFound { .. }), "{:?}", err.kind());
}

/// Bug this prevents: `--commit` silently ignored by a squash, so the user believes they
/// recorded something they did not.
#[test]
fn commit_with_another_style_is_a_usage_error() {
    for words in [
        &["fjo", "--squash", "--commit", SHA][..],
        &["fjo", "-s", "rebase", "--commit", SHA][..],
        &["fjo", "--commit", SHA][..],
    ] {
        let err = Strategy::resolve(&args(words)).expect_err("a commit with no manual merge");
        assert!(
            matches!(err.kind(), ErrorKind::Usage(m) if m.contains("manually-merged")),
            "{words:?}: {err:?}"
        );
    }
}

/// A branch name is refused by clap, before the runtime exists: Forgejo would resolve it to
/// wherever the branch points now, which is not what a manual merge should record.
#[test]
fn a_branch_name_is_refused_as_a_commit_at_parse_time() {
    #[derive(Debug, clap::Parser)]
    struct Harness {
        #[command(flatten)]
        args: Args,
    }
    let err = <Harness as clap::Parser>::try_parse_from([
        "fjo",
        "-s",
        "manually-merged",
        "--commit",
        "main",
    ])
    .expect_err("a branch is not a commit id");
    assert!(err.to_string().contains("git rev-parse"), "{err}");
}

/// Without a commit there is nothing for the server to record; refused locally, exit 2.
#[test]
fn manually_merged_without_commit_is_a_usage_error_and_sends_nothing() {
    let err = Strategy::resolve(&args(&["fjo", "-s", "manually-merged"])).expect_err("no commit");
    assert!(matches!(err.kind(), ErrorKind::Usage(m) if m.contains("--commit")), "{err:?}");
    assert_eq!(err.exit_code(), 2);
}

/// Bug this prevents: `fjo branch delete <head>` advised without its repository, which
/// deletes from whatever repository it is pasted in, and not from the fork the head is in.
#[test]
fn the_command_to_delete_a_head_names_its_repository_branch_and_host() {
    let pull =
        r#"{"number":7,"head":{"ref":"feat/a b","sha":"1","repo":{"full_name":"fork/proj"}}}"#;
    let fake = Arc::new(testing::on(
        testing::transport(),
        "GET",
        "/api/v1/repos/them/proj/pulls/7",
        Canned::json(200, pull),
    ));
    let argv =
        ["pr", "merge", "7", "-R", "them/proj", "-s", "manually-merged", "--commit", SHA, "-d"];
    let err = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
    assert_eq!(err.exit_code(), 2, "{err}");
    let hint = err.ctx.hint.as_deref().unwrap_or_default();
    assert!(hint.contains("fjo branch delete 'feat/a b' --host forge.test -R fork/proj"), "{hint}");
    assert!(fake.calls().iter().all(|c| c.method == *"GET"), "{:?}", fake.calls());
}

/// Bug this prevents: `--subject`/`--body` silently dropped by a manual merge, which writes
/// no merge commit to put them on.
#[test]
fn a_message_with_a_manual_merge_is_refused() {
    for flag in ["--subject", "--body"] {
        let err =
            Strategy::resolve(&args(&["fjo", "-s", "manually-merged", "--commit", SHA, flag, "x"]))
                .expect_err("no merge commit to write it on");
        assert!(matches!(err.kind(), ErrorKind::Usage(m) if m.contains("--subject")), "{err:?}");
    }
}

/// Bug this prevents: `-d` on a manual merge deleting the head branch outside Forgejo's own
/// post-merge path, which retargets pull requests stacked on that branch — deleted any other
/// way, they are closed. Refused before any request, naming how to do it by hand.
#[test]
fn delete_branch_with_a_manual_merge_is_refused() {
    let err = Strategy::resolve(&args(&["fjo", "-s", "manually-merged", "--commit", SHA, "-d"]))
        .expect_err("no deletion on the manual path");
    assert_eq!(err.exit_code(), 2);
    let ErrorKind::Usage(m) = err.kind() else { panic!("{err:?}") };
    assert!(m.contains("git push REMOTE --delete BRANCH`"), "{m}");
    let Strategy::Merge(Merge { delete_head, .. }) =
        Strategy::resolve(&args(&["fjo", "--squash", "-d"])).expect("a real merge")
    else {
        panic!("a real merge")
    };
    assert!(delete_head, "-d still reaches a real merge");
}

/// Bug this prevents: a flag that Forgejo ignores for what was asked (a message for a rebase, a
/// head to compare for a merge it schedules) accepted, as if it had been followed.
#[test]
fn a_flag_forgejo_would_ignore_is_refused() {
    for (words, says) in [
        (&["--rebase", "--subject", "x"][..], "writes no merge commit"),
        (&["--fast-forward-only", "-b", "x"], "writes no merge commit"),
        (&["--squash", "--subject", " "], "--subject is empty"),
        (&["--auto", "--match-head-commit", "1111111"], "whatever the head is"),
        (&["-s", "manually-merged", "--commit", SHA, "--auto"], "--auto does not apply"),
        (&["-s", "manually-merged", "--commit", SHA, "--admin"], "--admin"),
        (&["-s", "manually-merged", "--commit", SHA, "-F", "x"], "no message to set"),
    ] {
        let e = Strategy::resolve(&args(&[&["fjo"], words].concat())).expect_err("refused");
        assert_eq!(e.exit_code(), 2, "{words:?}");
        assert!(e.to_string().contains(says), "{words:?}: {e}");
    }
    let argv = ["fjo", "pr", "merge", "--disable-auto", "--squash"];
    assert!(crate::cli::command().try_get_matches_from(argv).is_err());
}

/// Bug this prevents: the wrong merge method, a merge message lost, or a head that nobody looked
/// at merged. Each is in the request, under Forgejo's names.
#[test]
fn what_was_asked_is_what_is_sent() {
    let fake = forge(&[pull(json!({})), merged()], &[(200, "")], &[]);
    let flags = ["--squash", "--subject", "Fix (#7)", "-b", "why", "--admin"];
    let (code, said, sent) = ran(&flags, &fake);
    assert_eq!(code, 0, "{said}");
    assert_eq!(
        sent,
        [json!({
            "Do": "squash", "MergeTitleField": "Fix (#7)", "MergeMessageField": "why",
            "delete_branch_after_merge": false, "merge_when_checks_succeed": false,
            "force_merge": true, "head_commit_id": HEAD,
        })]
    );
    let fake = forge(&[pull(json!({}))], &[(200, "")], &[]);
    let sent = ran(&["-s", "rebase"], &fake).2;
    assert_eq!((&sent[0]["Do"], &sent[0]["force_merge"]), (&json!("rebase"), &Value::Null));
}

#[test]
fn what_cannot_be_merged_is_refused_before_the_request() {
    for (with, flags, says) in [
        (json!({"draft": true}), &["--merge"][..], "fjo pr ready 7"),
        (json!({"draft": true}), &["--merge", "--auto"], "fjo pr ready 7"),
        (json!({"state": "closed"}), &["--merge"], "fjo pr reopen 7"),
        (
            json!({"base": {"repo": {"allow_squash_merge": true, "allow_rebase": true}}}),
            &["--auto"],
            "it allows -s rebase, -s squash",
        ),
        (json!({}), &["--merge", "--match-head-commit", "2222222"], "is 1111111, not 2222222"),
    ] {
        let fake = forge(&[pull(with)], &[(200, "")], &[]);
        let (code, said, sent) = ran(flags, &fake);
        assert_eq!(code, 1, "{said}");
        assert!(said.contains(says), "{said}");
        assert!(sent.is_empty(), "{sent:?}");
    }
    let fake = forge(&[pull(json!({}))], &[(200, "")], &[]);
    assert_eq!(ran(&["--merge", "--match-head-commit", "1111111"], &fake).0, 0);
}

/// Bug this prevents: a commit pushed while the command ran merged unseen, or the refusal of that
/// read as a merge to try again.
#[test]
fn a_push_in_between_is_said_and_nothing_is_merged() {
    let moved = pull(json!({"head": {"sha": PUSHED}}));
    let answer = (409, r#"{"message":"head out of date"}"#);
    let fake = forge(&[pull(json!({})), moved], &[answer], &[]);
    let (code, said, sent) = ran(&["--merge"], &fake);
    assert_eq!((code, sent.len()), (1, 1), "{said}");
    assert!(said.contains("its head is 2222222 now, and nothing was merged"), "{said}");
}

/// Why a merge failed, where Forgejo's own answer says nothing.
#[test]
fn a_failure_forgejo_does_not_explain_is_explained() {
    let conflict = (409, r#"{"Style":"rebase","StdOut":"","Err":{}}"#);
    let (code, said, _) = ran(&["--rebase"], &forge(&[pull(json!({}))], &[conflict], &[]));
    assert_eq!(code, 1);
    assert!(said.contains("cannot be merged into main with rebase"), "{said}");

    let blocked = r#"[{"number":3,"state":"open","html_url":"https://forge.test/o/r/issues/3"},
        {"number":2,"state":"closed","html_url":"https://forge.test/o/r/issues/2"}]"#;
    let more = [("issues/7/dependencies", blocked)];
    let fake = forge(&[pull(json!({}))], &[(500, r#"{"message":""}"#)], &more);
    let (code, said, sent) = ran(&["--merge"], &fake);
    assert_eq!((code, sent.len()), (1, 1), "{said}");
    assert!(said.contains("issues/3") && !said.contains("issues/2"), "{said}");
}

/// Bug this prevents: `pr merge` failing right after a push, or a merge into the base, because
/// Forgejo had not looked for conflicts yet, and a merge sent again and again.
#[tokio::test(start_paused = true)]
async fn forgejo_is_given_time_to_look_for_a_conflict() {
    const LATER: (u16, &str) = (405, r#"{"message":"Please try again later"}"#);
    let checking = pull(json!({"mergeable": false}));
    let found = |pr: &Value| common::Found {
        slug: RepoSlug::new("o", "r"),
        pr: serde_json::from_value(pr.clone()).expect("a pull request"),
    };
    let sent = async |fake: &Arc<FakeTransport>| {
        let (api, found) = (testing::api(fake.clone()), found(&checking));
        let sent = Merging { api: &api, found: &found };
        let sent = sent.send(&MergePullRequestOption::default()).await;
        (sent, testing::calls(fake, "POST", MERGE).len())
    };
    let fake = forge(&[checking.clone(), pull(json!({}))], &[LATER, (200, "")], &[]);
    let (result, posts) = sent(&fake).await;
    assert!(result.is_ok() && posts == 2, "{result:?} {posts}");

    let began = tokio::time::Instant::now();
    let fake = forge(std::slice::from_ref(&checking), &[LATER], &[]);
    let (result, posts) = sent(&fake).await;
    let e = result.expect_err("it conflicts");
    assert_eq!((e.exit_code(), posts, began.elapsed()), (1, 1, CHECKING));
    assert!(matches!(e.kind(), ErrorKind::StateConflict { server_message, .. }
        if server_message.contains("conflicts with main")));
}

/// Bug this prevents: a merge that is done told as one that failed, which running the command
/// again, or merging by hand, would do twice.
#[test]
fn a_failure_after_the_merge_says_that_it_is_merged() {
    let refused = (403, r#"{"message":"insufficient permission to delete head branch"}"#);
    let fake = forge(&[pull(json!({})), merged()], &[refused], &[]);
    let (code, said, sent) = ran(&["--merge", "-d"], &fake);
    assert_eq!((code, sent.len()), (1, 1), "{said}");
    assert!(said.contains("#7 was merged with merge"), "{said}");
    assert!(said.contains("fjo pr merge 7 --host forge.test -R o/r -d"), "{said}");
    assert!(!said.contains("branch delete"), "{said}");
    assert!(said.contains("insufficient permission"), "{said}");

    // The answer was lost, and everything is done.
    for flags in [&["--merge"][..], &["--merge", "-d"]] {
        let fake = forge(&[pull(json!({})), gone()], &[(502, "")], &[]);
        let (code, said, sent) = ran(flags, &fake);
        assert_eq!((code, sent.len()), (0, 1), "{said}");
    }
    // Not merged: the failure is what there is to say.
    let fake = forge(&[pull(json!({}))], &[(502, "")], &[]);
    assert_eq!(ran(&["--merge"], &fake).0, 7);
}

/// Bug this prevents: advice that closes the pull requests stacked on the branch. Forgejo has them go
/// into the base before it deletes it, and did not get to that; a deletion on its own closes them.
#[test]
fn a_branch_left_after_the_merge_is_not_to_be_deleted_under_a_stack() {
    let child =
        json!([{"number": 8, "state": "open", "head": {"ref": "top"}, "base": {"ref": "topic"}}]);
    let failed = (500, r#"{"message":"RetargetChildrenOnMerge"}"#);
    let child = child.to_string();
    let fake = forge(&[pull(json!({})), merged()], &[failed], &[("pulls", &child)]);
    let (code, said, _) = ran(&["--merge", "-d"], &fake);
    assert_eq!(code, 7, "{said}");
    let edit = said.find("fjo pr edit 8 --host forge.test -R o/r --base main");
    let again = said.find("fjo pr merge 7 --host forge.test -R o/r -d");
    assert!(edit.is_some() && edit < again, "{said}");
    assert!(!said.contains("branch delete"), "{said}");
}

#[test]
fn a_pull_request_merged_before_is_no_failure() {
    let refs = r#"[{"ref":"refs/pull/7/head","object":{"sha":"1111111111111111111111111111111111111111"}}]"#;
    let more = [("git/refs/pull/7/head", refs)];
    let fake = forge(&[merged()], &[(200, "")], &more);
    let (code, said, sent) = ran(&["--merge", "--subject", "x"], &fake);
    assert_eq!((code, sent.len()), (0, 0), "{said}");
    assert!(said.contains("#7 is merged already, so the message was not used"), "{said}");
    // Not at the commit that was looked at.
    let (code, said, _) = ran(&["--merge", "--match-head-commit", "2222222"], &fake);
    assert_eq!(code, 1);
    assert!(said.contains("is 1111111, not 2222222"), "{said}");

    // Somebody else was first.
    let fake = forge(&[pull(json!({})), merged()], &[(405, r#"{"message":""}"#)], &more);
    let (code, said, sent) = ran(&["--merge"], &fake);
    assert_eq!((code, sent.len()), (0, 1), "{said}");
    assert!(said.contains("#7 is merged already"), "{said}");
}

/// Bugs this prevents: a branch deleted that is protected, that another pull request comes from,
/// or that is not the pull request's; and pull requests into it closed without a word.
#[test]
fn a_head_branch_that_is_needed_is_kept() {
    let of = |with: Value, more: &[(&str, &str)]| {
        let fake = forge(&[pull(with), gone()], &[(200, "")], more);
        let (code, said, sent) = ran(&["--merge", "-d"], &fake);
        assert_eq!(code, 0, "{said}");
        (sent[0]["delete_branch_after_merge"] == json!(true), said)
    };
    assert!(of(json!({}), &[]).0);
    let fork = |push: bool| json!({"head": {"repo": {"full_name": "al/fork", "permissions": {"push": push}}}});
    let (deletes, _) = of(fork(false), &[]);
    assert!(!deletes, "a fork's branch that is not ours to delete");
    // The topic of a push over AGit, though there is a branch of that name.
    assert!(!of(json!({"flow": 1}), &[]).0);

    let other = r#"[{"number":9,"state":"open","base":{"ref":"release"},
        "head":{"ref":"topic","repo":{"full_name":"o/r"}}}]"#;
    for (with, more, says) in [
        (json!({"head": {"repo": {"default_branch": "topic"}}}), &[][..], "is the default branch"),
        (
            json!({}),
            &[("branches/topic", r#"{"name":"topic","protected":true}"#)],
            "a protection rule of o/r covers it",
        ),
        (json!({}), &[("pulls", other)], "o/r#9 comes from it too"),
    ] {
        let (deletes, said) = of(with, more);
        assert!(!deletes, "{said}");
        assert!(said.contains("branch topic was kept: ") && said.contains(says), "{said}");
    }
}

/// Bug this prevents: `-d` of no use for a fork whose pull requests are turned off or not ours to
/// see. A server that failed to answer is another matter: nothing is merged before that is known.
#[test]
fn a_fork_that_shows_no_pull_requests_does_not_keep_its_branch() {
    let fork = json!({"head": {"repo": {"full_name": "al/fork", "permissions": {"push": true}}}});
    let merging = |status: u16| {
        let fake =
            Arc::into_inner(forge(&[pull(fork.clone()), gone()], &[(200, "")], &[])).unwrap();
        let there = "/api/v1/repos/al/fork";
        let topic = Canned::json(200, r#"{"name":"topic"}"#);
        let fake = testing::on(fake, "GET", &format!("{there}/branches/topic"), topic);
        let none = Canned::json(status, r#"{"message":"no"}"#);
        let fake = Arc::new(testing::on(fake, "GET", &format!("{there}/pulls"), none));
        ran(&["--merge", "-d"], &fake)
    };
    for status in [403, 404] {
        let (code, said, sent) = merging(status);
        assert_eq!((code, &sent[0]["delete_branch_after_merge"]), (0, &json!(true)), "{said}");
        assert!(said.contains("al/fork into topic could not be looked for"), "{said}");
    }
    let (code, said, sent) = merging(500);
    assert_eq!((code, sent.len()), (7, 0), "{said}");
}

/// Bug this prevents: the command advised after a deletion that failed doing nothing, for a branch
/// of a fork, and succeeding. The merge deletes such a branch, so this does, unless it is needed.
#[test]
fn a_forks_branch_left_after_the_merge_is_deleted_later() {
    let again = |push: bool, at: &str, more: &[(&str, &str)]| {
        let fork = json!({
            "full_name": "al/fork", "permissions": {"push": push}, "has_pull_requests": true,
            "fork": true, "parent": {"full_name": "up/r"}, "forks_count": 1,
        });
        let mut pr = merged();
        pr["head"]["repo"] = fork;
        pr["head"]["sha"] = json!(at);
        let refs = format!(r#"[{{"ref":"refs/pull/7/head","object":{{"sha":"{HEAD}"}}}}]"#);
        let own = [("git/refs/pull/7/head", refs.as_str())];
        let mut fake = Arc::into_inner(forge(&[pr], &[(200, "")], &own)).unwrap();
        for (path, body) in more {
            let answer = match *body {
                "" => Canned::json(404, r#"{"message":"no"}"#),
                body => testing::one_page(body),
            };
            fake = testing::on(fake, "GET", &format!("/api/v1/repos/{path}"), answer);
        }
        let there = "/api/v1/repos/al/fork/branches/topic";
        let topic = format!(r#"{{"name":"topic","commit":{{"id":"{at}"}}}}"#);
        let fake = testing::on(fake, "GET", there, Canned::json(200, topic));
        let forks = testing::one_page(r#"[{"full_name":"x/fork"}]"#);
        let fake = testing::on(fake, "GET", "/api/v1/repos/al/fork/forks", forks);
        let fake = ["al/fork", "up/r", "x/fork"].into_iter().fold(fake, |fake, repo| {
            let pulls = format!("/api/v1/repos/{repo}/pulls");
            testing::on(fake, "GET", &pulls, testing::one_page("[]"))
        });
        let fake = Arc::new(testing::on(fake, "DELETE", there, Canned::new(204)));
        let (code, said, _) = ran(&["-d"], &fake);
        assert_eq!(code, 0, "{said}");
        (testing::calls(&fake, "DELETE", there).len(), said)
    };
    let (deleted, said) = again(true, HEAD, &[]);
    assert_eq!(deleted, 1, "{said}");
    let into = r#"[{"number":3,"state":"open","base":{"ref":"topic"},"head":{"ref":"x"}}]"#;
    // One that comes from it in a repository that is closed to the caller is said to be possible.
    let (deleted, said) = again(true, HEAD, &[("up/r/pulls", ""), ("x/fork/pulls", "")]);
    assert_eq!(deleted, 1, "{said}");
    assert!(said.contains("in the repository this one was forked from and 1 fork;"), "{said}");
    // Forgejo itself looks for these when it merges, and closes them when it is told to delete.
    let from = r#"[{"number":3,"state":"open","base":{"ref":"main"},
        "head":{"ref":"topic","repo":{"full_name":"al/fork"}}}]"#;
    for (push, at, more, why) in [
        (true, HEAD, &[("al/fork/pulls", from)][..], "deleting it would close al/fork#3"),
        (true, HEAD, &[("up/r/pulls", from)], "deleting it would close up/r#3"),
        (true, HEAD, &[("x/fork/pulls", from)], "deleting it would close x/fork#3"),
        (true, HEAD, &[("al/fork/pulls", "")], "the pull requests of al/fork could not be read"),
        (false, HEAD, &[], ""),
        (true, PUSHED, &[], "it is not at the commit that #7 was merged with"),
        (true, HEAD, &[("al/fork/pulls", into)], "deleting it would close al/fork#3"),
        (
            true,
            HEAD,
            &[("al/fork/branches/topic", r#"{"name":"topic","protected":true}"#)],
            "covers it",
        ),
    ] {
        let (deleted, said) = again(push, at, more);
        assert!(deleted == 0 && said.contains(why), "{said}");
    }
}

#[test]
fn what_forgejo_did_with_the_branch_is_read_back() {
    // It keeps the branch without a word when a pull request elsewhere comes from it.
    let fake = forge(&[pull(json!({})), merged()], &[(200, "")], &[]);
    let (code, said, _) = ran(&["--merge", "-d"], &fake);
    assert_eq!(code, 0);
    assert!(said.contains("Forgejo kept branch topic"), "{said}");

    let child = r#"[{"number":8,"state":"open","base":{"ref":"topic"},"head":{"ref":"next"}}]"#;
    let closed = r#"{"number":8,"state":"closed","base":{"ref":"topic"}}"#;
    let more = [("pulls", child), ("pulls/8", closed)];
    let fake = forge(&[pull(json!({})), gone()], &[(200, "")], &more);
    let (code, said, sent) = ran(&["--merge", "-d"], &fake);
    assert_eq!((code, &sent[0]["delete_branch_after_merge"]), (0, &json!(true)));
    assert!(said.contains("#8 went into topic and was closed with it"), "{said}");
}

/// A checkout on `topic`, which `merged` says whether all of it is in the head.
fn on_topic(merged: bool) -> FakeGit {
    let git = testing::checkout()
        .with_branch("topic")
        .with_rev("refs/heads/topic")
        .with_rev(&format!("{HEAD}^{{commit}}"));
    if merged { git.with_ancestor("refs/heads/topic", HEAD) } else { git }
}

/// Bug this prevents: `pr merge -d` throwing away commits that were never pushed.
#[test]
fn a_local_branch_with_more_than_was_merged_is_kept() {
    let fake = || forge(&[pull(json!({})), gone()], &[(200, "")], &[]);
    let (code, said, _) = ran_in(&["--merge", "-d"], &fake(), || on_topic(false));
    assert_eq!(code, 0);
    assert!(
        said.contains("local branch topic was kept: it has commits that #7 does not"),
        "{said}"
    );
    let (code, said, _) = ran_in(&["--merge", "-d"], &fake(), || on_topic(true));
    assert_eq!((code, said.contains("was kept")), (0, false), "{said}");
}

const STATUS: &str = "commits/1111111111111111111111111111111111111111/status";

/// Bug this prevents: `--auto` saying the pull request will be merged when nothing is left that
/// would make Forgejo look at it again, or when it merges at the first check, whichever it is.
#[test]
fn a_scheduled_merge_says_what_it_waits_for() {
    let rule = r#"{"name":"main","enable_status_check":true,"status_check_contexts":["ci"]}"#;
    let status = |state: &str| {
        format!(r#"{{"sha":"{HEAD}","statuses":[{{"id":1,"context":"ci","status":"{state}"}}]}}"#)
    };
    for (rule, state, says) in [
        (rule, "success", "every check that main requires has passed already"),
        (rule, "warning", "a check that main requires has failed (1 of 1 failed)"),
        (rule, "pending", ""),
        (r#"{"name":"main"}"#, "pending", "main requires no checks, so Forgejo merges #7 as soon"),
    ] {
        let more = [("branches/main", rule), (STATUS, &status(state))];
        let fake = forge(&[pull(json!({}))], &[(201, "")], &more);
        let (code, said, sent) = ran(&["--squash", "--auto", "-d"], &fake);
        assert_eq!(code, 0, "{said}");
        assert_eq!(said.is_empty(), says.is_empty(), "{state}: {said}");
        assert!(said.contains(says), "{state}: {said}");
        let sent = &sent[0];
        assert_eq!(sent["merge_when_checks_succeed"], json!(true));
        assert_eq!(sent["delete_branch_after_merge"], json!(true));
        assert_eq!(sent["head_commit_id"], Value::Null, "Forgejo does not look at it");
    }
}

#[test]
fn a_scheduled_merge_can_be_taken_back() {
    let already = r#"{"message":"pull request is already scheduled to auto merge"}"#;
    let fake = forge(&[pull(json!({}))], &[(409, already)], &[]);
    let (code, said, _) = ran(&["--squash", "--auto"], &fake);
    assert_eq!(code, 1);
    assert!(said.contains("fjo pr merge 7 --host forge.test -R o/r --disable-auto"), "{said}");

    let cancel = |status: u16| {
        let fake = testing::on(
            testing::transport(),
            "GET",
            PULL,
            Canned::json(200, pull(json!({})).to_string()),
        );
        let fake = testing::on(fake, "GET", "/api/v1/repos/o/r", Canned::json(200, "{}"));
        let fake = Arc::new(testing::on(fake, "DELETE", MERGE, Canned::new(status)));
        let (code, said, _) = ran(&["--disable-auto"], &fake);
        assert_eq!(testing::calls(&fake, "DELETE", MERGE).len(), 1);
        (code, said)
    };
    assert_eq!(cancel(204).0, 0);
    let (code, said) = cancel(404);
    assert_eq!(code, 1, "{said}");
    assert!(said.contains("no merge of #7 is scheduled"), "{said}");
}

/// Bug this prevents: the command offered in place of a schedule that will not happen dropping what
/// this one was given: the branch to delete, the message.
#[test]
fn the_merge_at_once_is_the_one_that_was_asked_for() {
    let rule = r#"{"name":"main","enable_status_check":true,"status_check_contexts":["ci"]}"#;
    let status =
        format!(r#"{{"sha":"{HEAD}","statuses":[{{"id":1,"context":"ci","status":"success"}}]}}"#);
    let more = [("branches/main", rule), (STATUS, status.as_str())];
    let fake = forge(&[pull(json!({}))], &[(201, "")], &more);
    let flags = ["--squash", "--auto", "-d", "--subject", "Fix it all", "-b", "in one"];
    let (code, said, _) = ran(&flags, &fake);
    assert_eq!(code, 0, "{said}");
    let whole = "fjo pr merge 7 --host forge.test -R o/r -s squash -d --subject 'Fix it all' \
                 --body 'in one'`";
    assert!(said.contains(whole), "{said}");
}

/// Bugs this prevents: `--auto` failing without a word about a schedule Forgejo may have made, and
/// without the reasons an immediate merge gives, though Forgejo merges at once when the checks have
/// passed.
#[test]
fn a_schedule_that_failed_is_explained_like_a_merge() {
    let fake = forge(&[pull(json!({}))], &[(502, "")], &[]);
    let (code, said, _) = ran(&["--squash", "--auto"], &fake);
    assert_eq!(code, 7, "{said}");
    assert!(
        said.contains("may be scheduled all the same")
            && said.contains("--disable-auto")
            && !said.contains("may have arrived"),
        "{said}"
    );

    let pushed = pull(json!({"head": {"sha": PUSHED}}));
    let conflict = (409, r#"{"message":"head out of date"}"#);
    let fake = forge(&[pull(json!({})), pushed], &[conflict], &[]);
    let (code, said, _) = ran(&["--squash", "--auto"], &fake);
    assert_eq!(code, 1, "{said}");
    assert!(said.contains("somebody pushed to #7"), "{said}");

    // Merged at once, and only the answer was lost.
    let fake = forge(&[pull(json!({})), gone()], &[(502, "")], &[]);
    let (code, said, _) = ran(&["--squash", "--auto", "-d"], &fake);
    assert_eq!((code, said.contains("scheduled")), (0, false), "{said}");
}

/// Bug this prevents: a merge that was recorded told as one that failed.
#[test]
fn a_manual_merge_whose_answer_was_lost_is_read_back() {
    let commit = format!(r#"{{"sha":"{SHA}"}}"#);
    let more = [("git/commits/0123456", commit.as_str())];
    let flags = ["-s", "manually-merged", "--commit", "0123456"];
    let after = |pr: Value| ran(&flags, &forge(&[pull(json!({})), pr], &[(502, "")], &more));
    let by = |sha: &str| pull(json!({"merged": true, "state": "closed", "merge_commit_sha": sha}));
    assert_eq!(after(by(SHA)).0, 0);
    let (code, said, _) = after(by(HEAD));
    assert_eq!(code, 1, "{said}");
    assert!(said.contains(&format!("merged already, by {HEAD}")), "{said}");
    assert_eq!(after(pull(json!({}))).0, 7);
}

/// Bug this prevents: `-s manually-merged` reaching the server with no `MergeCommitID`, which
/// Forgejo refuses, or with what its manual path ignores.
#[test]
fn a_manual_merge_sends_the_commit_alone() {
    let commit = format!(r#"{{"sha":"{SHA}"}}"#);
    let more = [("git/commits/0123456", commit.as_str())];
    let flags = ["-s", "manually-merged", "--commit", "0123456"];
    let fake = forge(&[pull(json!({"draft": true}))], &[(200, "")], &more);
    let (code, said, sent) = ran(&flags, &fake);
    assert_eq!(code, 0, "{said}");
    assert_eq!(sent, [json!({"Do": "manually-merged", "MergeCommitID": SHA})]);

    let by = |sha: &str| {
        let pr = pull(json!({"merged": true, "state": "closed", "merge_commit_sha": sha}));
        ran(&flags, &forge(&[pr], &[(200, "")], &more))
    };
    assert_eq!((by(SHA).0, by(SHA).2.len()), (0, 0));
    let (code, said, sent) = by(HEAD);
    assert_eq!((code, sent.len()), (1, 0));
    assert!(said.contains(&format!("#7 is merged already, by {HEAD}")), "{said}");
}

const COMMIT_ROUTE: &str = "/api/v1/repos/them/proj/git/commits/0123456";

async fn expand_with(reply: Canned) -> (Result<CommitSha>, Arc<FakeTransport>) {
    let t = Arc::new(testing::on(testing::transport(), "GET", COMMIT_ROUTE, reply));
    let api = testing::api_at(testing::EXAMPLE, t.clone());
    let typed = "0123456".parse().expect("an abbreviated id");
    (full_commit(&api, &RepoSlug::new("them", "proj"), &typed).await, t)
}

/// Bug this prevents: recording a manual merge under an abbreviated id. It is expanded
/// through the server first.
#[tokio::test]
async fn an_abbreviated_commit_is_expanded_to_the_full_id_before_it_is_sent() {
    let (expanded, t) = expand_with(Canned::json(200, format!(r#"{{"sha":"{SHA}"}}"#))).await;
    assert_eq!(expanded.expect("resolved"), SHA.parse::<CommitSha>().expect("full"));
    let call = &testing::calls(&t, "GET", COMMIT_ROUTE)[0];
    assert_eq!(call.query_param("stat"), Some("false"), "the cheap form");
}

/// Bug this prevents: a 40-digit `--commit` treated as full in a SHA-256 repository, where it
/// is an abbreviation of a 64-digit id. Forty digits are resolved like any other.
#[tokio::test]
async fn forty_digits_are_resolved_too_and_may_name_a_sha256_commit() {
    let full = format!("{SHA}{}", "ab".repeat(12));
    let route = format!("/api/v1/repos/them/proj/git/commits/{SHA}");
    let reply = Canned::json(200, format!(r#"{{"sha":"{full}"}}"#));
    let t = Arc::new(testing::on(testing::transport(), "GET", &route, reply));
    let api = testing::api_at(testing::EXAMPLE, t.clone());
    let slug = RepoSlug::new("them", "proj");
    let expanded = full_commit(&api, &slug, &SHA.parse().expect("an id")).await;
    assert_eq!(expanded.expect("resolved"), full.parse::<CommitSha>().expect("64"));
    assert_eq!(testing::calls(&t, "GET", &route).len(), 1);
}

/// Only a 500 reads as "possibly ambiguous". A gateway error is an outage, and keeps the
/// classifier's own error and exit code rather than a usage error blaming the input.
#[tokio::test]
async fn a_gateway_error_during_expansion_is_not_called_ambiguous() {
    for status in [502, 503, 504] {
        let (expanded, _) = expand_with(Canned::json(status, r#"{"message":"bad gateway"}"#)).await;
        let err = expanded.expect_err("an outage");
        assert!(!matches!(err.kind(), ErrorKind::Usage(_)), "{status}: {err:?}");
        assert_ne!(err.exit_code(), 2, "{status}");
    }
}

/// An unknown id, an ambiguous one (Forgejo answers a 500), and an answer that is not the
/// commit typed (a branch named like an id) are all refused, with nothing merged.
#[tokio::test]
async fn an_unknown_ambiguous_or_mismatched_commit_is_refused() {
    for (reply, says) in [
        (Canned::json(404, r#"{"message":"commit doesn't exist"}"#), "is not a commit"),
        (Canned::json(500, r#"{"message":"internal"}"#), "more than one commit"),
        (Canned::json(200, format!(r#"{{"sha":"{}"}}"#, "f".repeat(40))), "branch or tag"),
    ] {
        let (expanded, _) = expand_with(reply).await;
        let err = expanded.expect_err(says);
        assert!(matches!(err.kind(), ErrorKind::Usage(m) if m.contains(says)), "{err:?}");
    }
}

/// A 500 on a full id is the server failing, not an ambiguous abbreviation.
#[tokio::test]
async fn a_500_on_a_full_id_keeps_the_server_error() {
    let route = format!("/api/v1/repos/them/proj/git/commits/{SHA}");
    let t = Arc::new(testing::on(
        testing::transport(),
        "GET",
        &route,
        Canned::json(500, r#"{"message":"internal"}"#),
    ));
    let api = testing::api_at(testing::EXAMPLE, t);
    let slug = RepoSlug::new("them", "proj");
    let err = full_commit(&api, &slug, &SHA.parse().expect("an id")).await.expect_err("500");
    assert!(!matches!(err.kind(), ErrorKind::Usage(_)), "{err:?}");
    assert_eq!(err.exit_code(), 7);
}
