//! Whole `fjo release` command lines against a fake server.

use std::sync::Arc;

use forgejo_core::error::ErrorKind;
use forgejo_core::http::FakeTransport;
use forgejo_core::http::transport::Canned;

use crate::cmd::support::testing as t;

const TAGS: &str = "/api/v1/repos/o/r/releases/tags";
const ASSETS: &str = "/api/v1/repos/o/r/releases/3/assets";
const V1: &str = r#"{"id":3,"tag_name":"v1","name":"First","body":"old notes",
    "html_url":"https://forge.test/o/r/releases/tag/v1",
    "assets":[{"id":11,"name":"a.tgz","size":2},{"id":12,"name":"b.tgz","size":2}]}"#;
const V2: &str = r#"{"id":4,"tag_name":"v2","name":"Second","assets":[]}"#;
const NO: &str = r#"{"message":"not allowed"}"#;

/// `v1` with two assets and `v2` with none; whatever else is asked for is a 599.
fn forge() -> FakeTransport {
    let fake = t::on(t::transport(), "GET", &format!("{TAGS}/v1"), Canned::json(200, V1));
    t::on(fake, "GET", &format!("{TAGS}/v2"), Canned::json(200, V2))
}

/// What the command said, what it printed, and the requests it made.
fn run(argv: &[&str], fake: FakeTransport) -> (forgejo_core::Result<()>, String, Vec<String>) {
    let fake = Arc::new(fake);
    let argv: Vec<&str> = std::iter::once("release").chain(argv.iter().copied()).collect();
    let (result, printed) = t::run_captured(&argv, Arc::clone(&fake), t::checkout);
    (result, printed, t::requests(&fake))
}

/// The requests that `run` was refused before.
#[track_caller]
fn refused(argv: &[&str], fake: FakeTransport, code: i32, said: &str) -> Vec<String> {
    let (result, printed, sent) = run(argv, fake);
    let e = result.expect_err("a refusal");
    assert_eq!(e.exit_code(), code, "{argv:?}: {e}");
    let all = format!("{e} {}", e.ctx.hint.as_deref().unwrap_or_default());
    assert!(all.contains(said), "{argv:?}: {all}");
    t::assert_pasteable(&all);
    assert_eq!(printed, "", "{argv:?}");
    assert!(sent.iter().all(|r| r.starts_with("GET ")), "{argv:?} wrote: {sent:?}");
    sent
}

/// Bug this prevents: the first release deleted and the second found to be a typo.
#[test]
fn every_release_is_found_before_one_is_deleted() {
    let missing =
        |path: &str| t::on(forge(), "GET", path, Canned::json(404, r#"{"message":"not found"}"#));
    refused(
        &["delete", "v1", "v9", "--yes"],
        missing(&format!("{TAGS}/v9")),
        5,
        "nothing was changed",
    );
    refused(&["delete-asset", "v1", "a.tgz", "c.tgz", "--yes"], forge(), 2, "nothing was changed");
}

#[test]
fn several_are_deleted_and_print_one_document() {
    let fake = t::on(forge(), "DELETE", "/api/v1/repos/o/r/releases/3", t::empty());
    let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/releases/4", t::empty());
    let (result, printed, _) = run(&["delete", "v1", "v2", "--yes", "--json", "tag_name"], fake);
    result.expect("both are deleted");
    assert_eq!(printed, "[{\"tag_name\":\"v1\"},{\"tag_name\":\"v2\"}]\n");

    let fake = t::on(forge(), "DELETE", &format!("{ASSETS}/11"), t::empty());
    let fake = t::on(fake, "DELETE", &format!("{ASSETS}/12"), t::empty());
    let (result, printed, _) = run(&["delete-asset", "v1", "a.tgz", "b.tgz", "--yes"], fake);
    result.expect("both are deleted");
    assert_eq!(printed, "Deleted asset \"a.tgz\" from v1\nDeleted asset \"b.tgz\" from v1\n");
}

/// Bug this prevents: a tag left behind by one of several releases losing the release from the
/// output, though it is gone.
#[test]
fn a_tag_left_behind_beside_another_release_is_said() {
    let fake = t::on(forge(), "DELETE", "/api/v1/repos/o/r/releases/3", t::empty());
    let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/releases/4", t::empty());
    let fake = t::on(fake, "GET", REFS, refs(&["v1", "v2"]));
    let fake = t::on(fake, "GET", RELEASES, t::one_page(&format!("[{V1},{V2}]")));
    let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/tags/v1", Canned::json(403, NO));
    let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/tags/v2", t::empty());
    let (result, printed, _) = run(&["delete", "v1", "v2", "--cleanup-tag", "--yes"], fake);
    let e = result.expect_err("one tag is left");
    let ErrorKind::TargetsFailed { failed, total: 2, .. } = e.kind() else { panic!("{e:?}") };
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert!(failed[0].1.reason.contains("delete the git tag v1"), "{failed:?}");
    // What is left of it, not `release delete v1`, which is gone.
    use forgejo_core::error::render;
    let said = render::render(&e, render::Color::Never);
    let (_, advice) = said.split_once("what to do:").expect("advice");
    assert_eq!(advice.matches("1. fjo tag delete v1 ").count(), 1, "{advice}");
    assert!(!advice.contains("naming only these targets"), "{advice}");
    assert_eq!(
        printed,
        "Deleted release v1, but not its git tag\nDeleted release v2 and its git tag\n"
    );
}

const RELEASES: &str = "/api/v1/repos/o/r/releases";
const REFS: &str = "/api/v1/repos/o/r/git/refs/tags";

fn refs(tags: &[&str]) -> Canned {
    let refs: Vec<_> =
        tags.iter().map(|t| serde_json::json!({"ref": format!("refs/tags/{t}")})).collect();
    Canned::json(200, serde_json::Value::from(refs).to_string())
}

/// Bug this prevents: `release delete V1 --cleanup-tag` deleting `v1` and its git tag. Forgejo
/// finds a release by the lower case of its tag, so its answer can be another one.
#[test]
fn a_release_is_found_by_its_exact_tag_alone() {
    let releases = "/api/v1/repos/o/r/releases";
    let upper = r#"{"id":9,"tag_name":"V1","assets":[{"id":11,"name":"a.tgz","size":2}]}"#;
    // Whatever case is asked for, `v1` answers.
    let forge = |listed: String| {
        let fake = t::on(t::transport(), "GET", &format!("{TAGS}/V1"), Canned::json(200, V1));
        t::on(fake, "GET", releases, t::one_page(&listed))
    };
    for argv in [
        &["view", "V1"][..],
        &["download", "V1"],
        &["edit", "V1", "--title", "x"],
        &["delete", "V1", "--yes"],
        &["delete-asset", "V1", "a.tgz", "--yes"],
        &["edit-asset", "V1", "a.tgz", "--name", "b"],
        &["upload", "V1", "Cargo.toml"],
    ] {
        refused(argv, forge(format!("[{V1}]")), 5, "there is a release v1");
    }

    let fake = t::on(
        forge(format!("[{V1},{upper}]")),
        "DELETE",
        "/api/v1/repos/o/r/releases/9",
        t::empty(),
    );
    let (result, printed, _) = run(&["delete", "V1", "--yes"], fake);
    result.expect("the exact one, by its id");
    assert_eq!(printed, "Deleted release V1\n");
}

/// Bug this prevents: a release `V1` not found, because Forgejo comes to the tag `v1` first, whose
/// release was deleted, and answers 404 for a tag without one.
#[test]
fn a_release_behind_a_tag_of_another_case_is_found() {
    let missing = || {
        let gone = Canned::json(404, r#"{"message":"not found"}"#);
        let fake = t::on(t::transport(), "GET", &format!("{TAGS}/V1"), gone);
        crate::runtime::testing::probe_404();
        t::on(fake, "GET", "/api/v1/repos/o/r", Canned::json(200, "{}"))
    };
    let releases = "/api/v1/repos/o/r/releases";
    let upper = r#"[{"id":9,"tag_name":"V1"}]"#;
    let fake = t::on(missing(), "GET", releases, t::one_page(upper));
    let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/releases/9", t::empty());
    let (result, printed, _) = run(&["delete", "V1", "--yes"], fake);
    result.expect("the exact one, by its id");
    assert_eq!(printed, "Deleted release V1\n");

    let fake = t::on(missing(), "GET", releases, t::one_page(&format!("[{V2}]")));
    refused(&["view", "V1"], fake, 5, "there is no release V1");
}

/// Bug this prevents: the deletion of the git tag of `v1` taking `V1`'s, and `create V1` making
/// the release for the tag `v1`.
#[test]
fn a_tag_that_differs_in_case_alone_stops_what_goes_by_name() {
    let fake = t::on(forge(), "GET", REFS, refs(&["V1", "v1"]));
    let fake = t::on(fake, "GET", RELEASES, t::one_page(&format!("[{V1}]")));
    let fake = Arc::new(fake);
    let argv = ["release", "delete", "v1", "--cleanup-tag", "--yes"];
    let e = t::run_captured(&argv, Arc::clone(&fake), t::checkout).0.expect_err("a refusal");
    assert!(e.exit_code() == 2 && e.to_string().contains("also has a git tag V1"), "{e}");
    let hint = e.ctx.hint.as_deref().unwrap_or_default();
    // Its release by itself, then its tag.
    assert!(hint.contains("`fjo release delete v1 --host forge.test -R o/r` deletes"), "{hint}");
    assert!(hint.contains("Then `git push origin --delete refs/tags/v1` deletes"), "{hint}");
    assert!(t::requests(&fake).iter().all(|r| r.starts_with("GET ")));
    // A draft has no git tag, and is found by its tag all the same.
    let draft = format!(r#"[{V1},{{"id":9,"tag_name":"V1","draft":true}}]"#);
    let fake = t::on(forge(), "GET", REFS, refs(&["v1"]));
    let fake = t::on(fake, "GET", RELEASES, t::one_page(&draft));
    refused(&["delete", "v1", "--cleanup-tag", "--yes"], fake, 2, "also has a release V1");
    let fake = t::on(t::transport(), "GET", REFS, refs(&["v1"]));
    refused(&["create", "V1"], fake, 2, "the repository has a tag v1");
}

/// Bug this prevents: `delete DRAFT --cleanup-tag` saying it deleted a git tag there never was.
/// Forgejo makes the tag when a draft is published, and answers 204 for the tag of a deleted
/// draft either way.
#[test]
fn the_tag_of_a_draft_is_asked_for_before_it_is_deleted() {
    let draft = r#"{"id":3,"tag_name":"v3","draft":true}"#;
    for (tags, printed_line) in [
        (Canned::json(404, r#"{"message":"not found"}"#), "Deleted release v3\n"),
        (refs(&["v2", "v3"]), "Deleted release v3 and its git tag\n"),
    ] {
        let tagged = tags.status == 200;
        let fake = t::on(t::transport(), "GET", &format!("{TAGS}/v3"), Canned::json(200, draft));
        let fake = t::on(fake, "GET", REFS, tags);
        let fake = t::on(fake, "GET", RELEASES, t::one_page(&format!("[{draft}]")));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r", Canned::json(200, "{}"));
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/releases/3", t::empty());
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/tags/v3", t::empty());
        crate::runtime::testing::probe_404();
        let (result, printed, sent) = run(&["delete", "v3", "--cleanup-tag", "--yes"], fake);
        result.expect("the draft is deleted");
        assert_eq!(printed, printed_line);
        let deletes = sent.iter().filter(|r| r.starts_with("DELETE")).count();
        assert_eq!(deletes, 1 + usize::from(tagged), "{sent:?}");
    }
    // A tag nobody could ask about stops it with the draft still there.
    let fake = t::on(t::transport(), "GET", &format!("{TAGS}/v3"), Canned::json(200, draft));
    let fake = t::on(fake, "GET", REFS, Canned::json(403, NO));
    refused(&["delete", "v3", "--cleanup-tag", "--yes"], fake, 1, "HTTP 403");
}

/// Bug this prevents: `and its git tag` of a tag that is still there, which Forgejo answers with a
/// 204 when it took the row of a deleted draft for it.
#[test]
fn a_tag_that_is_still_there_was_not_deleted_with_its_release() {
    let fake = t::on(forge(), "DELETE", "/api/v1/repos/o/r/releases/3", t::empty());
    let fake = t::on(fake, "GET", REFS, refs(&["v1"]));
    let fake = t::on(fake, "GET", RELEASES, t::one_page(&format!("[{V1}]")));
    let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/tags/v1", t::empty());
    let there = r#"{"name":"v1","commit":{"sha":"f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed"}}"#;
    let fake = t::on(fake, "GET", "/api/v1/repos/o/r/tags/v1", Canned::json(200, there));
    let (result, _, _) = run(&["delete", "v1", "--cleanup-tag", "--yes"], fake);
    use forgejo_core::error::render;
    let said = render::render(&result.expect_err("the tag is there"), render::Color::Never);
    assert!(said.contains("release v1 was deleted"), "{said}");
    assert!(said.contains("--delete refs/tags/v1` deletes it"), "{said}");
    assert!(!said.contains("fjo tag delete"), "{said}");
}

/// Bug this prevents: `--clobber` deleting the old asset first, so a refused upload left the
/// release with neither.
#[test]
fn a_replacement_is_uploaded_before_the_old_asset_is_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.tgz");
    std::fs::write(&file, "new").unwrap();
    let file = file.display().to_string();

    let interim = r#"{"id":20,"name":"fjo-replacing-a.tgz","size":3}"#;
    let fake = t::on(forge(), "POST", ASSETS, Canned::json(201, interim));
    let fake = t::on(fake, "DELETE", &format!("{ASSETS}/11"), t::empty());
    let fake = t::on(
        fake,
        "PATCH",
        &format!("{ASSETS}/20"),
        Canned::json(201, r#"{"id":20,"name":"a.tgz","size":3}"#),
    );
    let fake = Arc::new(fake);
    let argv = ["release", "upload", "v1", &file, "--clobber"];
    let (result, printed) = t::run_captured(&argv, Arc::clone(&fake), t::checkout);
    result.expect("it is replaced");
    assert_eq!(printed, "Uploaded a.tgz (3 B)\n");
    let writes: Vec<String> =
        t::requests(&fake).into_iter().filter(|r| !r.starts_with("GET")).collect();
    assert_eq!(
        writes,
        [format!("POST {ASSETS}"), format!("DELETE {ASSETS}/11"), format!("PATCH {ASSETS}/20")]
    );
    // The extension stays last: Forgejo checks it against the types it allows on a release.
    let post = &t::calls(&fake, "POST", ASSETS)[0];
    assert_eq!(post.query_param("name"), Some("fjo-replacing-a.tgz"));
    assert_eq!(
        t::body(&fake, "PATCH", &format!("{ASSETS}/20")),
        serde_json::json!({"name": "a.tgz"})
    );
}

/// Bug this prevents: nothing on standard output for a release, or an asset of it, that is there,
/// because an asset after it was refused or the release could not be read back: a script lost its
/// address and its id.
#[test]
fn what_was_made_is_printed_when_a_later_step_fails() {
    let dir = tempfile::tempdir().unwrap();
    let [one, two] = ["one", "two"].map(|name| {
        let path = dir.path().join(name);
        std::fs::write(&path, name).unwrap();
        path.display().to_string()
    });
    let page = "https://forge.test/o/r/releases/tag/v3";
    let made = |assets: &str| {
        format!(r#"{{"id":3,"tag_name":"v3","html_url":"{page}","assets":[{assets}]}}"#)
    };
    let one_there = r#"{"id":20,"name":"one","size":3}"#;
    let releases = "/api/v1/repos/o/r/releases";
    let create = ["create", "v3", &one, &two];
    let id = ["--jq", ".id"];
    let text = format!("Created release v3\n{page}\nUploaded one\n");
    for (argv, back, printed) in [
        (create.to_vec(), true, text.as_str()),
        ([&create[..], &["--jq", ".assets[].name"]].concat(), true, "one\n"),
        ([&create[..], &id].concat(), false, "3\n"),
        ([&create[..2], &id].concat(), false, "3\n"),
        (vec!["upload", "v1", &one, &two], true, "Uploaded one (3 B)\n"),
        (["upload", "v1", &one, &two, "--jq", ".[].id"].to_vec(), true, "20\n"),
    ] {
        let fake = t::on(forge(), "GET", "/api/v1/repos/o/r/tags", Canned::json(200, "[]"));
        let fake = t::on(fake, "POST", releases, Canned::json(201, made("")));
        let fake = t::on_fn(fake, "POST", ASSETS, move |c| match c.query_param("name") {
            Some("two") => Canned::json(422, NO),
            _ => Canned::json(201, one_there),
        });
        let read = if back { Canned::json(200, made(one_there)) } else { Canned::json(500, NO) };
        let fake = t::on(fake, "GET", &format!("{releases}/3"), read);
        let (result, out, _) = run(&argv, fake);
        let e = result.expect_err("a step failed");
        assert!(matches!(e.kind(), ErrorKind::PartlyDone { .. }), "{argv:?}: {e:?}");
        assert_eq!(out, printed, "{argv:?}");
    }
}

/// Bug this prevents: a filter that fails on what was made taking the place of the step that
/// failed: "the command itself succeeded", exit 1, for a release without one of its assets.
#[test]
fn a_failed_print_does_not_hide_the_failed_step() {
    let dir = tempfile::tempdir().unwrap();
    let [one, two] = ["one", "two"].map(|name| {
        let path = dir.path().join(name);
        std::fs::write(&path, name).unwrap();
        path.display().to_string()
    });
    let releases = "/api/v1/repos/o/r/releases";
    let made = r#"{"id":3,"tag_name":"v3","html_url":"https://forge.test/r/v3"}"#;
    let bad = ["--jq", "error(\"bad\")"];
    for (argv, back, step) in [
        (["create", "v3", &one, &two], true, "upload"),
        (["create", "v3", &one, &two], false, "upload"),
        (["create", "v3", &one, "--draft"], false, "read the release back"),
        (["upload", "v1", &one, &two], true, "upload"),
    ] {
        let fake = t::on(forge(), "GET", "/api/v1/repos/o/r/tags", Canned::json(200, "[]"));
        let fake = t::on(fake, "POST", releases, Canned::json(201, made));
        let fake = t::on_fn(fake, "POST", ASSETS, move |c| match c.query_param("name") {
            Some("two") => Canned::json(500, NO),
            _ => Canned::json(201, r#"{"id":20,"name":"one","size":3}"#),
        });
        let read = if back { Canned::json(200, made) } else { Canned::json(500, NO) };
        let fake = t::on(fake, "GET", &format!("{releases}/3"), read);
        let argv = [&["release"], &argv[..], &bad, &["-R", "o/r"]].concat();
        let said = t::run_both(&argv, &std::sync::Arc::new(fake), t::checkout);
        let e = said.result.expect_err("a step failed");
        assert_eq!(e.exit_code(), 7, "{argv:?}: {e}");
        let ErrorKind::PartlyDone { failed, .. } = e.kind() else { panic!("{argv:?}: {e:?}") };
        assert!(failed[0].0.starts_with(step), "{argv:?}: {failed:?}");
        assert!(said.err.contains("could not print what was done: "), "{argv:?}: {}", said.err);
    }
}

/// A 413 leaves the old asset where it is. Only one that is about a quota says that deleting it
/// could help: a proxy's limit on the size of a file refuses the new one all the same.
#[test]
fn a_413_while_replacing_keeps_the_old_asset() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.tgz");
    std::fs::write(&file, "new").unwrap();
    let file = file.display().to_string();
    for (body, advises) in [(r#"{"message":"quota exceeded"}"#, true), ("Too Large", false)] {
        let fake = t::on(forge(), "POST", ASSETS, Canned::json(413, body));
        let (result, _, sent) = run(&["upload", "v1", &file, "--clobber"], fake);
        let e = result.expect_err("refused");
        assert!(matches!(e.kind(), ErrorKind::QuotaExceeded { .. }), "{e:?}");
        assert!(!sent.iter().any(|r| r.starts_with("DELETE")), "{sent:?}");
        let hint = e.ctx.hint.as_deref().unwrap_or_default();
        assert!(hint.contains("the old asset is still there"), "{hint}");
        let command = "`fjo api -X DELETE repos/o/r/releases/3/assets/11 --host forge.test`";
        assert_eq!(hint.contains(command), advises, "{hint}");
    }
}

/// `release upload v1 a.tgz [more] --clobber` against `v1` with `assets`: what it said, and the
/// writes it made, each by the last part of its path.
fn clobber(assets: &str, fake: FakeTransport) -> (forgejo_core::Result<()>, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.tgz");
    std::fs::write(&file, "new").unwrap();
    let file = file.display().to_string();
    let v1 = format!(r#"{{"id":3,"tag_name":"v1","assets":{assets}}}"#);
    // Before the caller's: what it serves is never this.
    let fake = t::on(fake, "GET", &format!("{TAGS}/v1"), Canned::json(200, v1));
    let fake = t::on(fake, "GET", "/api/v1/repos/o/r", Canned::json(200, "{}"));
    crate::runtime::testing::probe_404();
    let (result, _, sent) = run(&["upload", "v1", &file, "--clobber"], fake);
    let writes = sent.iter().filter(|r| !r.starts_with("GET"));
    (result, writes.map(|r| r.replace(ASSETS, "")).collect())
}

/// The new asset arrives as 20 and is renamed; `gone` are deleted.
fn taking_a_replacement(gone: &[i64]) -> FakeTransport {
    let asset = |name: &str| Canned::json(201, format!(r#"{{"id":20,"name":"{name}","size":3}}"#));
    let fake = t::on(t::transport(), "POST", ASSETS, asset("fjo-replacing-a.tgz"));
    let fake = t::on(fake, "PATCH", &format!("{ASSETS}/20"), asset("a.tgz"));
    gone.iter().fold(fake, |f, id| t::on(f, "DELETE", &format!("{ASSETS}/{id}"), t::empty()))
}

/// Bug this prevents: `fjo-replacing-a.tgz`, there because the answer to an upload was lost,
/// staying on the release for good. It goes with the old asset once the new one is safe, by its
/// id; and it is not touched before, since it may be the only copy there is.
#[test]
fn what_an_earlier_replacement_left_is_replaced_too() {
    let left = r#"{"id":15,"name":"fjo-replacing-a.tgz"}"#;
    let old = r#"{"id":11,"name":"a.tgz"},{"id":12,"name":"a.tgz"},{"id":13,"name":"A.tgz"}"#;
    for (assets, gone) in
        [(format!("[{left},{old}]"), &[11, 12, 15][..]), (format!("[{left}]"), &[15])]
    {
        let (result, writes) = clobber(&assets, taking_a_replacement(gone));
        result.expect("it is replaced");
        let deletes = gone.iter().map(|id| format!("DELETE /{id}"));
        let all = std::iter::once("POST ".to_owned()).chain(deletes);
        assert_eq!(writes, all.chain(["PATCH /20".to_owned()]).collect::<Vec<_>>());

        let refused = t::on(t::transport(), "POST", ASSETS, Canned::json(403, NO));
        let (result, writes) = clobber(&assets, refused);
        result.expect_err("nothing was uploaded");
        assert_eq!(writes, ["POST "], "nothing is deleted for an upload that failed");
    }
}

/// Without `--clobber` nothing is deleted, whatever its name.
#[test]
fn an_upload_that_replaces_nothing_leaves_what_an_earlier_one_left() {
    let left = r#"{"id":3,"tag_name":"v1","assets":[{"id":15,"name":"fjo-replacing-Cargo.toml"}]}"#;
    let fake = t::on(t::transport(), "GET", &format!("{TAGS}/v1"), Canned::json(200, left));
    let fake = t::on(fake, "POST", ASSETS, Canned::json(201, r#"{"id":20,"name":"Cargo.toml"}"#));
    let (result, _, sent) = run(&["upload", "v1", "Cargo.toml"], fake);
    result.expect("it is uploaded");
    assert_eq!(sent[1..], [format!("POST {ASSETS}")]);
}

/// Bug this prevents: an upload whose answer was lost saying nothing of the asset it may have
/// made.
#[test]
fn a_replacement_with_no_answer_names_what_it_may_have_left() {
    let old = r#"[{"id":11,"name":"a.tgz"}]"#;
    let (result, writes) = clobber(old, t::on(t::transport(), "POST", ASSETS, Canned::lost()));
    let e = result.expect_err("no answer");
    let hint = e.ctx.hint.as_deref().unwrap_or_default();
    assert!(hint.contains("it is the asset fjo-replacing-a.tgz"), "{hint}");
    let said = forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
    assert!(!said.contains("may have arrived"), "said twice: {said}");
    assert_eq!(writes, ["POST "]);

    // Lost while renaming: the asset may have either name, and only another upload fits both.
    let lost = t::on(t::transport(), "PATCH", &format!("{ASSETS}/20"), Canned::lost());
    let interim = Canned::json(201, r#"{"id":20,"name":"fjo-replacing-a.tgz"}"#);
    let lost = t::on(lost, "POST", ASSETS, interim);
    let lost = t::on(lost, "DELETE", &format!("{ASSETS}/11"), t::empty());
    let e = clobber(old, lost).0.expect_err("no answer");
    let ErrorKind::PartlyDone { failed, retry, .. } = e.kind() else { panic!("{e:?}") };
    let hint = failed[0].1.hint.as_deref().unwrap_or_default();
    assert!(hint.contains("the new file is the asset fjo-replacing-a.tgz"), "{hint}");
    assert_eq!(retry.len(), 1, "{retry:?}");
    let retry = retry[0].to_string();
    assert!(
        retry.starts_with("fjo release upload v1 /") && retry.ends_with(" --clobber"),
        "{retry}"
    );
}

/// Someone else deleted the old asset first: that is as good. A 404 that is not about the asset
/// (a page from a proxy) is a failure, and the rename does not go ahead as though it were gone.
#[test]
fn an_old_asset_that_is_gone_already_does_not_stop_a_replacement() {
    let old = r#"[{"id":11,"name":"a.tgz"}]"#;
    let answered =
        |answer| t::on(taking_a_replacement(&[]), "DELETE", &format!("{ASSETS}/11"), answer);
    let (result, writes) = clobber(old, answered(Canned::json(404, r#"{"message":"not found"}"#)));
    result.expect("it is replaced");
    assert_eq!(writes, ["POST ", "DELETE /11", "PATCH /20"]);

    let (result, writes) = clobber(old, answered(Canned::html(404, "<html>nothing here</html>")));
    let e = result.expect_err("the old asset may still be there");
    assert!(matches!(e.kind(), ErrorKind::PartlyDone { .. }), "{e:?}");
    assert_eq!(writes, ["POST ", "DELETE /11"]);
}

#[test]
fn an_asset_is_renamed_by_its_name() {
    let renamed = Canned::json(201, r#"{"id":11,"name":"A.tgz"}"#);
    let fake = Arc::new(t::on(forge(), "PATCH", &format!("{ASSETS}/11"), renamed));
    // To a name that differs from its own in case alone.
    let argv = ["release", "edit-asset", "v1", "a.tgz", "--name", "A.tgz"];
    let (result, printed) = t::run_captured(&argv, Arc::clone(&fake), t::checkout);
    result.expect("it is renamed");
    assert_eq!(printed, "Renamed asset \"a.tgz\" to \"A.tgz\" on v1\n");
    assert_eq!(
        t::body(&fake, "PATCH", &format!("{ASSETS}/11")),
        serde_json::json!({"name": "A.tgz"})
    );

    refused(&["edit-asset", "v1", "a.tgz", "--name", "a.tgz"], forge(), 2, "already called");
    let taken = "`fjo release delete-asset v1 b.tgz --host forge.test -R o/r`";
    refused(&["edit-asset", "v1", "a.tgz", "--name", "b.tgz"], forge(), 2, taken);
}

/// Bug this prevents: `delete-asset a.tgz` typed a second time deleting `A.tgz`.
#[test]
fn an_asset_is_changed_by_its_exact_name_only() {
    let near = "did you mean \"a.tgz\"?";
    refused(&["delete-asset", "v1", "A.TGZ", "--yes"], forge(), 2, near);
    refused(&["edit-asset", "v1", "A.TGZ", "--name", "x"], forge(), 2, near);
}

/// Bug this prevents: one of two assets of one name, which Forgejo accepts, deleted or renamed as
/// if it were the only one.
#[test]
fn two_assets_of_one_name_are_told_apart_by_id() {
    let twins = r#"{"id":3,"tag_name":"v1","assets":[{"id":11,"name":"a"},{"id":12,"name":"a"}]}"#;
    let forge = || t::on(t::transport(), "GET", &format!("{TAGS}/v1"), Canned::json(200, twins));
    let by_id = "fjo api -X DELETE repos/o/r/releases/3/assets/11";
    refused(&["delete-asset", "v1", "a", "--yes"], forge(), 2, by_id);
    refused(&["edit-asset", "v1", "a", "--name", "b"], forge(), 2, by_id);
    refused(&["download", "v1"], forge(), 2, by_id);
}

#[test]
fn no_tag_is_the_latest_release() {
    let latest = "/api/v1/repos/o/r/releases/latest";
    let fake = t::on(t::transport(), "GET", latest, Canned::json(200, V1));
    let (result, printed, sent) = run(&["view", "--json", "tag_name"], fake);
    result.expect("the latest");
    assert_eq!((printed.as_str(), sent.len()), ("{\"tag_name\":\"v1\"}\n", 1));

    let fake = t::on(t::transport(), "GET", latest, Canned::json(200, V1));
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/archive/v1.zip",
        Canned::bytes(200, "application/zip", "ZIP"),
    );
    let dir = tempfile::tempdir().unwrap();
    let to = dir.path().display().to_string();
    let (result, _, _) = run(&["download", "-A", "zip", "-D", &to], fake);
    result.expect("its archive");
    assert_eq!(std::fs::read(dir.path().join("v1.zip")).unwrap(), b"ZIP");

    for argv in [&["view"][..], &["download"], &["download", "-A", "zip"]] {
        let none = Canned::json(404, r#"{"message":"not found"}"#);
        let fake = t::on(t::transport(), "GET", latest, none);
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r", Canned::json(200, "{}"));
        refused(argv, fake, 5, "`fjo release list --host forge.test -R o/r`");
    }
}

/// `--order asc` is the oldest of all of them, not the oldest of the newest page.
#[test]
fn the_oldest_come_first_when_asked() {
    let list = |argv: &[&str]| {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on_fn(fake, "GET", "/api/v1/repos/o/r/releases", |call| {
            let page: i64 = call.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
            let ids = (page <= 2).then(|| [5 - page * 2 + 1, 5 - page * 2]);
            let items: Vec<String> = ids
                .into_iter()
                .flatten()
                .map(|n| format!(r#"{{"id":{n},"tag_name":"v{n}"}}"#))
                .collect();
            Canned::json(200, format!("[{}]", items.join(",")))
        });
        let (result, printed, _) = run(argv, fake);
        result.expect("a list");
        printed
    };
    let tags = |argv: &[&str]| list(&[&["list", "--jq", ".[].tag_name"], argv].concat());
    assert_eq!(tags(&["--order", "asc", "-L", "2"]), "v1\nv2\n");
    assert_eq!(tags(&["--order", "desc", "-L", "2"]), "v4\nv3\n");
    assert_eq!(tags(&["-L", "2"]), "v4\nv3\n");
}

/// Bug this prevents: `release edit v1 -n ''` answering "Updated" with the notes as they were.
/// Forgejo takes an empty title or empty notes for ones that were not sent.
#[test]
fn an_edit_that_forgejo_would_ignore_is_refused() {
    refused(&["edit", "v1", "-n", ""], t::transport(), 2, "Forgejo keeps the notes");
    refused(&["edit", "v1", "--title", ""], t::transport(), 2, "Forgejo keeps the title");
}

/// Bug this prevents: a new directory left behind by a download that brought nothing.
#[test]
fn a_failed_download_makes_no_directory() {
    let dir = tempfile::tempdir().unwrap();
    let to = dir.path().join("new").display().to_string();
    let (result, _, _) = run(&["download", "v1", "-D", &to], forge());
    result.expect_err("the assets are not served");
    assert!(!dir.path().join("new").exists());
}

/// Bug this prevents: a connection that broke partway through a download reported as a failed
/// local file operation, with advice to look for disk space.
#[test]
fn a_download_cut_off_partway_is_a_network_failure_and_leaves_no_file() {
    use forgejo_core::error::render;
    for held in [None, Some("mine")] {
        let dir = tempfile::tempdir().unwrap();
        if let Some(held) = held {
            std::fs::write(dir.path().join("a.tgz"), held).unwrap();
        }
        let to = dir.path().display().to_string();
        let half = Canned::bytes(200, "application/gzip", "half").cut_off();
        let url = "/o/r/releases/download/v1/a.tgz";
        let release = format!(
            r#"{{"id":1,"tag_name":"v1","assets":[{{"id":11,"name":"a.tgz","size":9,
                "browser_download_url":"https://git.example.org{url}"}}]}}"#
        );
        let fake = t::on(t::transport(), "GET", &format!("{TAGS}/v1"), Canned::json(200, release));
        let fake = t::on(fake, "GET", url, half);
        let (result, ..) = run(&["download", "v1", "-D", &to, "-p", "a.tgz", "--clobber"], fake);
        let failure = result.expect_err("half a file");
        let said = render::render(&failure, render::Color::Never);
        assert_eq!(failure.exit_code(), 6, "{said}");
        assert!(said.contains("was lost partway") && !said.contains("df -h"), "{said}");
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(left.len(), usize::from(held.is_some()), "{left:?}");
        assert_eq!(std::fs::read_to_string(dir.path().join("a.tgz")).ok().as_deref(), held);
    }
}

/// Bug this prevents: the first asset saved and the second then refused as already there, so
/// that exit 2 no longer meant that nothing was done.
#[test]
fn every_destination_is_checked_before_a_download() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("b.tgz"), "mine").unwrap();
    let to = dir.path().display().to_string();
    let sent = refused(&["download", "v1", "-D", &to], forge(), 2, "b.tgz already exists");
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(!dir.path().join("a.tgz").exists());
}
