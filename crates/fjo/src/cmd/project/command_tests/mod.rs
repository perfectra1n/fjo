//! Whole `fjo project` commands against a fake Forgejo: what each sends, and what it says.

use forgejo_core::error::{ErrorKind, Result};
use forgejo_core::http::FakeTransport;
use forgejo_core::http::transport::Canned;

use crate::cmd::support::testing as t;

/// The index page of the boards under `base` that are open, or of those that are closed.
fn index(base: &str, boards: &[(i64, &str, bool)], closed: bool) -> String {
    let row = |(id, title, _): &(i64, &str, bool)| {
        let link = format!("/{base}/projects/{id}");
        let offers = if closed { "open" } else { "close" };
        format!(
            r#"<li class="milestone-card"><a class="muted tw-break-anywhere" href="{link}">{title}</a>
               <a class="link-action" href data-url="{link}/{offers}">x</a></li>"#
        )
    };
    let rows: String = boards.iter().filter(|board| board.2 == closed).map(row).collect();
    format!(r#"<div class="milestone-list">{rows}</div>"#)
}

/// A Forgejo whose `base` has `boards`, each with the edit form [`form`] and taking every write.
fn forge(base: &str, boards: &[(i64, &str, bool)]) -> FakeTransport {
    forge_on(t::transport(), base, boards)
}

/// [`forge`], where the routes `fake` has already come first.
fn forge_on(fake: FakeTransport, base: &str, boards: &[(i64, &str, bool)]) -> FakeTransport {
    let (open, closed) = (index(base, boards, false), index(base, boards, true));
    let landing = format!("/{base}/projects");
    let fake = t::on_fn(fake, "GET", &landing.clone(), move |call| {
        let page = match (call.query_param("page"), call.query_param("state")) {
            (Some("1"), Some("closed")) => closed.clone(),
            (Some("1"), _) => open.clone(),
            _ => index("", &[], false),
        };
        Canned::html(200, page)
    });
    boards.iter().fold(fake, |fake, (id, title, _)| {
        let board = format!("{landing}/{id}");
        let ok = || Canned::json(200, r#"{"ok":true}"#);
        let fake = t::on(fake, "GET", &format!("{board}/edit"), Canned::html(200, form(title)));
        let taken = Canned::new(303).with_header("location", landing.clone());
        let fake = t::on(fake, "POST", &format!("{board}/edit"), taken);
        let fake = t::on(fake, "POST", &format!("{board}/close"), ok());
        t::on(fake, "POST", &format!("{board}/delete"), ok())
    })
}

fn form(title: &str) -> String {
    format!(
        r#"<input name="title" placeholder="Title" value="{title}" autofocus required>
           <textarea name="content" placeholder="D">a &lt;b&gt; &amp; c</textarea>
           <input type="hidden" name="card_type" value="text_only">"#
    )
}

/// Run `fjo project <args>` in a checkout of `o/r`: how it ended, what it printed, and each write
/// as `METHOD path body`.
fn run(args: &[&str], fake: FakeTransport) -> (Result<()>, String, Vec<String>, usize) {
    let fake = std::sync::Arc::new(fake);
    let (result, printed) =
        t::run_captured(&[&["project"], args].concat(), fake.clone(), t::checkout);
    let calls = fake.calls();
    let writes = calls.iter().filter(|c| c.method != "GET");
    let writes = writes.map(|c| format!("{} {} {}", c.method, c.path, c.body_str())).collect();
    (result, printed, writes, calls.len())
}

/// `args` is a usage error that says each of `said`, and nothing was written.
#[track_caller]
fn refused(args: &[&str], fake: FakeTransport, said: &[&str]) {
    let (result, printed, writes, _) = run(args, fake);
    let e = result.expect_err("a refusal");
    assert_eq!(e.exit_code(), 2, "{args:?}: {e}");
    let all = format!("{e} {}", e.ctx.hint.as_deref().unwrap_or_default());
    for words in said {
        assert!(all.contains(words), "{args:?}: {words:?} is not in: {all}");
    }
    assert_eq!((printed.as_str(), writes.len()), ("", 0), "{args:?}: {writes:?}");
}

/// Bug this prevents: `--id 4 --yes` with the title of another board deleting board 4, and a title
/// two boards answer to being resolved to whichever came first.
#[test]
fn a_title_names_one_board_or_is_refused() {
    let boards = || forge("o/r", &[(3, "Roadmap", false), (4, "roadmap", true), (5, "Q1", false)]);
    let closes = |args: &[&str]| {
        let (result, _, writes, _) = run(args, boards());
        result.unwrap_or_else(|e| panic!("{args:?}: {e}"));
        writes
    };
    assert_eq!(closes(&["close", "q1"]), ["POST /o/r/projects/5/close "]);
    assert_eq!(closes(&["close", "Roadmap"]), ["POST /o/r/projects/3/close "], "exact wins");
    assert_eq!(closes(&["close", "ROADMAP", "--id", "4"]), ["POST /o/r/projects/4/close "]);

    refused(&["close", "ROADMAP"], boards(), &["ids 3, 4", "--id <ID>"]);
    refused(&["delete", "Q1", "--id", "4", "--yes"], boards(), &["board 4 is called \"roadmap\""]);
    refused(&["delete", "Q1", "--id", "9", "--yes"], boards(), &["no board with id 9"]);
    refused(&["close", "Q1", "Roadmap", "--id", "3"], boards(), &["one title"]);
    // `column` has no `--id`: the way out is the command that has.
    refused(
        &["column", "add", "ROADMAP", "New"],
        boards(),
        &["`fjo project edit Roadmap --host forge.test -R o/r --id 3 --title 'NEW TITLE'`"],
    );
}

/// Bug this prevents: the first board deleted before the second is found to be a typo, and the
/// index read again for each board named.
#[test]
fn several_boards_are_found_before_one_is_changed() {
    let boards = || forge("o/r", &[(3, "Q1", false), (5, "Q2", false)]);
    refused(&["delete", "Q1", "Q3", "--yes"], boards(), &["nothing was changed"]);
    let (result, printed, writes, requests) = run(&["delete", "Q1", "Q2", "--yes"], boards());
    result.expect("both are deleted");
    assert_eq!(writes, ["POST /o/r/projects/3/delete ", "POST /o/r/projects/5/delete "]);
    assert_eq!(printed, "✓ deleted board \"Q1\"\n✓ deleted board \"Q2\"\n");
    // Open and closed boards, each until a page is empty, once.
    assert_eq!(requests, 2 + 3);
}

/// Bug this prevents: an edit of the title clearing the description and the card type, which the
/// form replaces together.
#[test]
fn an_edit_sends_back_what_it_does_not_change() {
    let boards = || forge("o/r", &[(3, "Q1", true), (5, "Q2", false)]);
    for (flags, body) in [
        (&["--title", "Q9"][..], "title=Q9&content=a+%3Cb%3E+%26+c&card_type=text_only"),
        (&["--description", "new"], "title=Q1&content=new&card_type=text_only"),
        (
            &["--card-type", "images-and-text"],
            "title=Q1&content=a+%3Cb%3E+%26+c&card_type=images_and_text",
        ),
        // Its own title in another case is not another board's.
        (&["--title", "q1"], "title=q1&content=a+%3Cb%3E+%26+c&card_type=text_only"),
    ] {
        let (result, _, writes, _) = run(&[&["edit", "Q1"], flags].concat(), boards());
        result.unwrap_or_else(|e| panic!("{flags:?}: {e}"));
        // A repository's closed board stays closed, so nothing closes it again.
        assert_eq!(writes, [format!("POST /o/r/projects/3/edit {body}")], "{flags:?}");
    }
    refused(&["edit", "Q1"], boards(), &["nothing to change"]);
    refused(&["edit", "Q1", "--title", "q2"], boards(), &["\"Q2\" (id 5)", "another title"]);
    refused(&["edit", "Q1", "--title", " "], boards(), &["--title cannot be empty"]);
    // Forgejo would answer this with a success and keep the description.
    refused(&["edit", "Q1", "--description", ""], boards(), &["keeps the description"]);
}

/// Bug this prevents: a closed board of an organisation open again after its title was edited,
/// because Forgejo's form for an owner's board always opens it.
#[test]
fn an_owners_closed_board_is_closed_again_after_an_edit() {
    const BOARDS: &[(i64, &str, bool)] = &[(3, "Q1", true), (5, "Q2", false)];
    let boards = || forge("o/-", BOARDS);
    let edit = ["edit", "Q1", "--title", "Q9", "--owner", "o"];
    let (result, printed, writes, _) = run(&edit, boards());
    result.expect("edited");
    assert_eq!(printed, "✓ updated board \"Q9\"\n");
    assert_eq!(writes.len(), 2, "{writes:?}");
    assert_eq!(writes[1], "POST /o/-/projects/3/close ");

    let (result, _, writes, _) = run(&["edit", "Q2", "--title", "Q9", "--owner", "o"], boards());
    result.expect("edited");
    assert_eq!(writes.len(), 1, "an open board needs no more: {writes:?}");

    let refuses = t::on(t::transport(), "POST", "/o/-/projects/3/close", Canned::new(500));
    let (result, printed, _, _) = run(&edit, forge_on(refuses, "o/-", BOARDS));
    let e = result.expect_err("it is open");
    let ErrorKind::PartlyDone { what, retry, .. } = e.kind() else { panic!("{e}") };
    assert_eq!(what, "board \"Q9\" was updated, which opened it");
    let retry: Vec<String> = retry.iter().map(ToString::to_string).collect();
    assert_eq!(retry, ["fjo project close Q9 --host forge.test --owner o --id 3"]);
    assert_eq!(printed, "");
}

/// Bug this prevents: an owner's closed board left open by an edit whose answer was lost, with
/// nothing to say so; and one that somebody else opened closed, with "updated" for an edit that
/// never arrived.
#[test]
fn an_edit_with_no_answer_does_not_leave_the_board_open() {
    // What the edit form holds once the edit has been sent, if it can be read.
    let after = |flags: [&str; 2], held: Option<&'static str>| {
        let edited = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sent = std::sync::Arc::clone(&edited);
        let path = "/o/-/projects/3/edit";
        let fake = t::on_fn(t::transport(), "POST", path, move |_| {
            sent.store(true, std::sync::atomic::Ordering::Relaxed);
            Canned::new(502)
        });
        let fake = t::on_fn(fake, "GET", path, move |_| {
            let held =
                if edited.load(std::sync::atomic::Ordering::Relaxed) { held } else { Some("Q1") };
            held.map_or_else(|| Canned::new(502), |title| Canned::html(200, form(title)))
        });
        let args = [&["edit", "Q1", "--owner", "o"][..], &flags].concat();
        run(&args, forge_on(fake, "o/-", &[(3, "Q1", true)]))
    };
    let rename = ["--title", "Q9"];

    let (result, printed, writes, _) = after(rename, Some("Q9"));
    result.expect("it was edited, and is closed again");
    assert_eq!(printed, "✓ updated board \"Q9\"\n");
    assert_eq!(writes[1..], ["POST /o/-/projects/3/close "]);

    // Not edited yet, not to be found out, and an edit that changes nothing.
    for (flags, held, title) in [
        (rename, Some("Q1"), "Q9"),
        (rename, None, "Q9"),
        (["--card-type", "text-only"], Some("Q1"), "Q1"),
    ] {
        let (result, _, writes, _) = after(flags, held);
        let e = result.expect_err("nobody knows");
        assert_eq!((e.ctx.status, writes.len()), (Some(502), 1), "{e}: {writes:?}");
        let hint = e.ctx.hint.as_deref().unwrap_or_default();
        let close = format!("`fjo project close {title} --host forge.test --owner o --id 3`");
        assert!(hint.contains(&close) && hint.contains("may still"), "{hint}");
        use forgejo_core::error::render::{Color, render};
        let said = render(&e, Color::Never);
        assert!(!said.contains("may have arrived"), "said twice: {said}");
    }
}

/// Bug this prevents: a second board of a title, which leaves neither reachable by it.
#[test]
fn create_makes_no_second_board_of_a_title() {
    let boards = || {
        let landed = Canned::new(303).with_header("location", "/o/r/projects");
        t::on(forge("o/r", &[(3, "Q1", true)]), "POST", "/o/r/projects/new", landed)
    };
    let (result, _, writes, _) = run(&["create", "Q2", "--card-type", "text-only"], boards());
    result.expect("made");
    assert_eq!(
        writes,
        ["POST /o/r/projects/new title=Q2&content=&template_type=none&card_type=text_only"]
    );
    let update =
        |flags: &[&str]| run(&[&["create", "q1", "--update-existing"], flags].concat(), boards());
    let (result, printed, writes, _) = update(&["--description", "new"]);
    result.expect("updated");
    assert_eq!(printed, "✓ updated board \"Q1\"\n");
    assert_eq!(
        writes,
        ["POST /o/r/projects/3/edit title=Q1&content=new&card_type=text_only"],
        "its title stays as it is"
    );

    refused(&["create", "q1"], boards(), &["\"Q1\" (id 3)", "--update-existing"]);
    refused(&["create", "q1", "--update-existing"], boards(), &["nothing to change"]);
    refused(
        &["create", "q1", "--update-existing", "--from-template", "basic-kanban"],
        boards(),
        &["only for the columns of a new one"],
    );
}

/// Issue 7, whose database id is 70, on the board that `link` and `title` name.
fn on_board(fake: FakeTransport, link: &str, title: &str) -> FakeTransport {
    let page = format!(
        r#"<div data-issue-id="70"></div><div class="ui jump select-project dropdown"></div>
           <div class="ui select-project list"><div class="selected">
           <a class="item muted sidebar-item-link" href="{link}"><svg></svg>{title}</a></div></div>"#
    );
    let fake = t::on(fake, "GET", "/o/r/issues/7", Canned::html(200, page));
    t::on(fake, "POST", "/o/r/issues/projects", Canned::json(200, r#"{"ok":true}"#))
}

/// Bug this prevents: an issue taken off a board other than the one named, since Forgejo is only
/// told "no board"; and a success for an issue that was on none.
#[test]
fn a_card_is_removed_from_the_board_it_is_on() {
    let boards = || forge("o/r", &[(3, "Q1", false), (5, "Q2", false)]);
    let on = || on_board(boards(), "/o/r/projects/3", "Q1");
    for named in [&[][..], &["--project", "q1"]] {
        let (result, printed, writes, _) = run(&[&["card", "remove", "7"], named].concat(), on());
        result.unwrap_or_else(|e| panic!("{named:?}: {e}"));
        assert_eq!(printed, "✓ took #7 off \"Q1\"\n");
        assert_eq!(writes, ["POST /o/r/issues/projects issue_ids=70"]);
    }
    refused(&["card", "remove", "7", "--project", "Q2"], on(), &["on board \"Q1\", not on \"Q2\""]);
    let none = Canned::html(200, r#"<div data-issue-id="70"></div>"#);
    let none = t::on(boards(), "GET", "/o/r/issues/7", none);
    refused(&["card", "remove", "7"], none, &["#7 is not on a board"]);
}

/// Bug this prevents: `card add --owner` posted under `/o/-/`, where there is no such route. The
/// issue's repository is what takes it, whosever the board is.
#[test]
fn an_issue_is_put_on_an_owners_board_through_its_own_repository() {
    let boards = || on_board(forge("o/-", &[(3, "Q1", false)]), "/o/-/projects/9", "Other");
    let (result, _, writes, _) =
        run(&["card", "add", "7", "--project", "Q1", "--owner", "o"], boards());
    result.expect("added");
    assert_eq!(writes, ["POST /o/r/issues/projects issue_ids=70"]);
    refused(
        &["card", "add", "7", "--project", "Q1", "--owner", "else"],
        boards(),
        &["an issue of o/r can be on a board of o/r or of o"],
    );
}
