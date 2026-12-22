//! Reading a project board out of the HTML Forgejo renders for it.
//!
//! # Why this file exists, and why it is only this file
//!
//! Forgejo has no JSON read for a board. Every *write* is a JSON endpoint — the board's own
//! JavaScript posts to them — but `ViewProject` renders `templates/projects/view.tmpl` and that
//! is the only way to learn what is on a board. So one function has to know what that template
//! looks like.
//!
//! **All markup knowledge in the command group lives here.** Nothing else in `cmd::project`
//! contains a tag name, a class or an attribute. That is deliberate: this is the one part of
//! layer 0 pinned to Forgejo's *templates* rather than its routes, so it is the part most likely
//! to rot, and when it does the damage should be one file and one test rather than ten commands
//! failing in ten ways.
//!
//! # Why there is no HTML parser here
//!
//! `scraper`/`html5ever` would cost roughly 1.5–2 MB, against a release binary budget
//! (`mise run budget-check`) with about 384 KiB of headroom. A real parser would also buy less
//! than it looks: the template is machine-generated and carries explicit `data-` hooks precisely
//! so its own JavaScript can find these elements, so the thing being matched is a stable
//! attribute, not arbitrary nesting. A scanner over those hooks is the right size of tool.
//!
//! What it is NOT is a general HTML parser, and it must not grow into one. If a future Forgejo
//! stops putting the ids in attributes, the answer is a JSON endpoint or a real parser, not a
//! cleverer scanner.
//!
//! # Pinned by a real page
//!
//! `tests/fixtures/projects/view-16.0.5.html` is a board captured from the pinned Forgejo image,
//! and `view-16.0.5.facts.json` beside it is what this must produce from it. That pair is the
//! whole reason this can be trusted: it is a recording of the real template, not a guess at it.

use forgejo_core::error::{Error, Result, usage};
use forgejo_core::types::ids::{ColumnId, IssueId, IssueIndex, ProjectId};
use forgejo_core::web::{VERIFIED_AGAINST, decode_entities};

use crate::cmd::support;
use crate::global::GlobalOpts;

/// A board, as read from its page.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Board {
    pub id: ProjectId,
    pub title: String,
    pub columns: Vec<Column>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Column {
    pub id: ColumnId,
    pub title: String,
    /// `None` when the column has no custom colour.
    ///
    /// Absence, not an empty string: the template omits the `style` attribute entirely for a
    /// default column, so "no colour" and "colour I could not read" are different facts and
    /// only the first is normal.
    pub color: Option<String>,
    pub sorting: i64,
    /// Whether this is the board's default column — where issues land when added with no column.
    ///
    /// Derived from the **absence** of the "set as default" action: the template renders
    /// `…/{id}/default` for every column except the one that already is it. Reading an absence
    /// is uncomfortable, but it is what the template exposes, and the alternative is worse —
    /// Forgejo refuses to delete the default column with a bare `errors.New`, which
    /// `ctx.ServerError` turns into a **500 with no message**. Without this a user gets
    /// "500 Internal Server Error" for something that is entirely their answerable mistake.
    pub default: bool,
    pub cards: Vec<Card>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Card {
    /// The issue's per-repository index — what a user means by "#42".
    pub number: IssueIndex,
    /// The issue's internal database id — what the move endpoint wants.
    ///
    /// These are equal in a repository whose issues were all created in it, which is exactly
    /// the shape of a test fixture and exactly why the distinction is easy to lose. They
    /// diverge as soon as an issue is transferred in, and a move posted with the wrong one
    /// silently targets another issue.
    pub id: IssueId,
    pub title: String,
}

/// One board as the index page lists it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ProjectRef {
    pub id: ProjectId,
    pub title: String,
    pub closed: bool,
}

// --------------------------------------------------------------------------- the hooks
//
// Every string the template contributes, in one place, so a template change is a diff in this
// block rather than a hunt through the functions below.

const TITLE_OPEN: &str = r#"<h2 class="tw-mb-0 tw-flex-1 tw-break-anywhere">"#;
/// Around the columns, there with none of them too.
const COLUMNS: &str = r#"<div id="project-board">"#;
const COLUMN_OPEN: &str = r#"<div class="project-column""#;
const COLUMN_TITLE: &str = r#"project-column-title-label">"#;
const CARD_ID: &str = r#"data-issue=""#;
const CARD_TITLE: &str = r#"class="issue-card-title"#;
const ISSUE_ID: &str = r#"data-issue-id=""#;
const ISSUE_BOARD: &str = r#"<div class="ui select-project list">"#;
/// The menu to pick one from, there wherever [`ISSUE_BOARD`] is.
const ISSUE_BOARD_MENU: &str = "select-project";
const ISSUE_BOARD_SELECTED: &str = r#"<div class="selected">"#;
const ISSUE_BOARD_LINK: &str = r#"<a class="item muted sidebar-item-link" href=""#;
const FORM_TITLE: &str = r#"<input name="title""#;
const FORM_DESCRIPTION: &str = r#"<textarea name="content""#;
const FORM_CARD_TYPE: &str = r#"name="card_type" value=""#;
/// Around the boards, there with none of them too (`templates/projects/list.tmpl`).
const INDEX_LIST: &str = r#"<div class="milestone-list">"#;
const INDEX_CARD: &str = r#"<li class="milestone-card">"#;
const INDEX_LINK: &str = r#"<a class="muted tw-break-anywhere" href=""#;

/// Read the board `id` out of the page Forgejo rendered for it.
///
/// The id is the caller's, from the URL it asked for: the page carries it only on its columns, and
/// a board created without a template has none.
pub fn parse_board(id: ProjectId, html: &str) -> Result<Board> {
    let title = between(html, TITLE_OPEN, "</h2>")
        .map(|t| decode_entities(t.trim()))
        .ok_or_else(|| rotted("the board's title"))?;

    let columns = parse_columns(html)?;

    Ok(Board { id, title, columns })
}

/// The internal database id of an issue, from its own page.
///
/// The move endpoint wants this, not the `#42` a user types — they are equal in a repository
/// whose issues were all created in it and diverge as soon as one is transferred in, and a move
/// posted with the wrong one silently targets a different issue.
///
/// Read from the web page rather than from `GET /api/v1/repos/{o}/{r}/issues/{n}` **so that
/// `fjo project` needs only a web session**. Using the API here would mean every card command
/// required an API token *as well*, which defeats the point: these routes exist precisely
/// because the API cannot reach them, and asking for a second credential to use the first is a
/// poor bargain. Found by running `card add` with only a session and watching it 404.
pub fn parse_issue_id(html: &str) -> Result<IssueId> {
    attr_value(html, ISSUE_ID).and_then(|v| v.parse().ok()).ok_or_else(|| rotted("the issue's id"))
}

/// The board an issue is on, by id and title, from the sidebar of its own page
/// (`templates/repo/issue/view_content/sidebar/projects.tmpl`). `None` when it is on none, which
/// is also what a repository without boards shows. An issue is on at most one.
pub fn parse_issue_board(html: &str) -> Result<Option<(ProjectId, String)>> {
    // Not an issue's page, which has the id whatever is in its sidebar.
    parse_issue_id(html)?;
    if !html.contains(ISSUE_BOARD_MENU) {
        return Ok(None);
    }
    let selected = html
        .split_once(ISSUE_BOARD)
        .and_then(|(_, after)| between(after, ISSUE_BOARD_SELECTED, "</div>"))
        .ok_or_else(|| rotted("the board the issue is on"))?;
    let Some((_, link)) = selected.split_once(ISSUE_BOARD_LINK) else { return Ok(None) };
    let id = link
        .split_once('"')
        .and_then(|(href, _)| href.rsplit('/').next()?.parse().ok())
        .ok_or_else(|| rotted("the board the issue is on"))?;
    // The icon comes first, and a title has no `>` of its own: the template escapes it.
    let title = between(link, ">", "</a>")
        .and_then(|inner| inner.rsplit('>').next())
        .map(|t| decode_entities(t.trim()))
        .ok_or_else(|| rotted("the title of the board the issue is on"))?;
    Ok(Some((id, title)))
}

/// What a board's edit form holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Form {
    pub title: String,
    pub description: String,
    /// The card type as the form spells it, which is how it is sent back.
    pub card_type: String,
}

/// Read a board's edit form (`templates/projects/new.tmpl`, at `/projects/{id}/edit`).
pub fn parse_form(html: &str) -> Result<Form> {
    let title = between(html, FORM_TITLE, ">")
        .and_then(|tag| attr_value(tag, r#" value=""#))
        .map(decode_entities)
        .ok_or_else(|| rotted("the title in the edit form"))?;
    // Not trimmed: it is sent back as it is.
    let description = between(html, FORM_DESCRIPTION, "</textarea>")
        .and_then(|field| field.split_once('>'))
        .map(|(_, text)| decode_entities(text))
        .ok_or_else(|| rotted("the description in the edit form"))?;
    let card_type = attr_value(html, FORM_CARD_TYPE)
        .map(decode_entities)
        .ok_or_else(|| rotted("the card type in the edit form"))?;
    Ok(Form { title, description, card_type })
}

/// Read the boards out of `/{owner}/{repo}/projects`.
///
/// The index is a separate template from the board itself (`projects/list.tmpl`), so it gets its
/// own function rather than a flag on [`parse_board`] — they share no markup beyond the id
/// living in a URL.
///
/// State comes from *which* action link the template rendered, not from a class: an open board
/// offers `…/close` and a closed one offers `…/open`. That is a `{{if .IsClosed}}` in the
/// template, so it is exactly as reliable as the field itself.
///
/// A page without the list is not this one, and says nothing about which boards there are.
pub fn parse_index(html: &str) -> Result<Vec<ProjectRef>> {
    if !html.contains(INDEX_LIST) {
        return Err(rotted("the list of boards"));
    }
    let mut out = Vec::new();
    for card in html.split(INDEX_CARD).skip(1) {
        let href = match between(card, INDEX_LINK, "\"") {
            Some(h) => h,
            // A `milestone-card` with no project link is not a board row. Skipping is right
            // here (unlike a card with no title, which would under-report a board): the class
            // is shared with the milestone list, so a stray match is expected, not corruption.
            None => continue,
        };
        let Some(id) =
            href.trim_end_matches('/').rsplit('/').next().and_then(|n| n.parse::<ProjectId>().ok())
        else {
            continue;
        };
        let title = between(card, &format!("{INDEX_LINK}{href}\">"), "</a>")
            .map(|t| decode_entities(t.trim()))
            .ok_or_else(|| rotted("a board's title"))?;
        // `…/open` offered means it is currently closed, and vice versa.
        let closed = card.contains(&format!("data-url=\"{href}/open\""));
        out.push(ProjectRef { id, title, closed });
    }
    Ok(out)
}

fn parse_columns(html: &str) -> Result<Vec<Column>> {
    let mut columns = Vec::new();
    // `split` rather than a running cursor: each column's markup runs to the next column's open
    // tag, so the chunks are exactly the per-column regions, and the first piece is the page
    // header, which is discarded.
    for chunk in html.split(COLUMN_OPEN).skip(1) {
        let open_tag = chunk.split_once('>').map_or(chunk, |(t, _)| t);
        let id = attr_value(open_tag, r#"data-id=""#)
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| rotted("a column's id"))?;
        let sorting = attr_value(open_tag, r#"data-sorting=""#)
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| rotted("a column's position"))?;
        let title = between(chunk, COLUMN_TITLE, "<")
            .map(|t| decode_entities(t.trim()))
            .ok_or_else(|| rotted("a column's title"))?;

        // See `Column::default`: the action is rendered for every column but the default one.
        let default = !chunk.contains(&format!("/{id}/default\""));
        columns.push(Column {
            id,
            title,
            color: colour_of(open_tag),
            sorting,
            default,
            cards: cards_in(chunk)?,
        });
    }
    if columns.is_empty() && !html.contains(COLUMNS) {
        return Err(rotted("the board's columns"));
    }
    Ok(columns)
}

/// `style="background: #1f883d !important; color: #fff !important"` -> `#1f883d`.
///
/// Returns `None` for a column with no `style` at all, which is what an uncoloured column looks
/// like, and also for a `style` this does not understand — both mean "no colour to show", and
/// neither is worth failing a whole board over.
fn colour_of(open_tag: &str) -> Option<String> {
    let style = attr_value(open_tag, r#"style=""#)?;
    let after = style.split_once("background:")?.1.trim_start();
    let value = after.split([';', ' ']).next()?.trim();
    value.starts_with('#').then(|| value.to_owned())
}

fn cards_in(chunk: &str) -> Result<Vec<Card>> {
    let mut cards = Vec::new();
    // Split on the id attribute rather than on the card's class: `issue-card` is a PREFIX of
    // `issue-card-icon` and `issue-card-title`, so matching the class would find three elements
    // per card and two of them have no issue on them.
    for piece in chunk.split(CARD_ID).skip(1) {
        let id = piece
            .split_once('"')
            .and_then(|(v, _)| v.parse().ok())
            .ok_or_else(|| rotted("a card's issue id"))?;
        let anchor = match piece.split_once(CARD_TITLE) {
            Some((_, rest)) => rest,
            // A card element with no title link is not a card this can describe. Failing is
            // right: silently dropping it would under-report a board, and a user acting on a
            // board that is missing a card is worse than an error.
            None => return Err(rotted("a card's title link")),
        };
        let href = attr_value(anchor, r#"href=""#).ok_or_else(|| rotted("a card's issue link"))?;
        let number = href
            .rsplit('/')
            .next()
            .and_then(|n| n.parse().ok())
            .ok_or_else(|| rotted("a card's issue number"))?;
        let title = between(anchor, ">", "</a>")
            .map(|t| decode_entities(t.trim()))
            .ok_or_else(|| rotted("a card's title"))?;
        cards.push(Card { number, id, title });
    }
    Ok(cards)
}

/// The text between two markers, starting after the first.
fn between<'a>(hay: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let rest = hay.split_once(open)?.1;
    Some(rest.split_once(close)?.0)
}

/// The value of an attribute written exactly as `name="`, up to the closing quote.
fn attr_value<'a>(hay: &'a str, name: &str) -> Option<&'a str> {
    between(hay, name, "\"")
}

/// The board page did not have the shape this was written against.
///
/// Names the version this was verified against, because that is the one moment the pin is worth
/// mentioning: a board that parses fine needs no commentary about which Forgejo it came from.
/// The caller adds the server's own version, which it can only learn by asking.
fn rotted(what: &str) -> Error {
    let page = support::Reach::of(&GlobalOpts::default())
        .command("web GET")
        .operand("OWNER/REPO/projects/ID");
    usage(format!(
        "could not find {what} on the board page. `fjo project` reads Forgejo's own board \
         template, which is not a documented API and changes between releases; it was verified \
         against Forgejo {VERIFIED_AGAINST}. Use `{page}` to see the page itself."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The real page, and the real answer.
    ///
    /// Asserts the WHOLE structure against the recorded ground truth rather than probing for a
    /// substring: a scanner that found one column and gave up would satisfy almost any looser
    /// check, and "it parsed" is not the property that matters.
    #[test]
    fn the_captured_board_parses_to_its_recorded_facts() {
        let html = include_str!("../../../tests/fixtures/projects/view-16.0.5.html");
        let facts: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/projects/view-16.0.5.facts.json"
        ))
        .expect("the ground truth is valid JSON");

        let got = parse_board(ProjectId::new(1), html).expect("the captured page parses");
        let want = serde_json::to_value(&got).expect("a board serialises");

        assert_eq!(want["id"], facts["project"]["id"]);
        assert_eq!(want["title"], facts["project"]["title"]);
        assert_eq!(
            want["columns"], facts["columns"],
            "the parsed columns must match the recorded ground truth exactly"
        );
    }

    /// Bug this prevents: showing a user `Fix &lt;script&gt; &amp; &#34;quotes&#34;`, which looks
    /// almost right and is wrong in a way that would survive review.
    #[test]
    fn a_card_title_is_entity_decoded() {
        let html = include_str!("../../../tests/fixtures/projects/view-16.0.5.html");
        let board = parse_board(ProjectId::new(1), html).expect("parses");
        let title = board
            .columns
            .iter()
            .flat_map(|c| &c.cards)
            .map(|c| c.title.as_str())
            .find(|t| t.contains("script"))
            .expect("the fixture carries an entity-bearing title");
        assert_eq!(title, r#"Fix <script> & "quotes""#);
    }

    /// Bug this prevents: reading `issue-card-icon` and `issue-card-title` as cards, because
    /// `issue-card` is a prefix of both. That would treble every column's card count.
    #[test]
    fn card_counting_is_not_confused_by_the_prefixed_class_names() {
        let html = include_str!("../../../tests/fixtures/projects/view-16.0.5.html");
        let board = parse_board(ProjectId::new(1), html).expect("parses");
        let total: usize = board.columns.iter().map(|c| c.cards.len()).sum();
        assert_eq!(total, 3, "the fixture has exactly three cards");
        assert!(
            board.columns.iter().any(|c| c.cards.is_empty()),
            "and at least one empty column, which must parse as empty rather than fail"
        );
    }

    /// The index page.
    ///
    /// **Weaker evidence than the board test above, and worth knowing why.** That one runs
    /// against a page captured from the pinned image; this markup is assembled from
    /// `templates/projects/list.tmpl` at v16.0.5 instead, because no index page was captured.
    /// So it pins that this code reads the template as written, not that the template renders
    /// this. The live integration test is what closes that gap.
    fn index_page() -> String {
        // Two boards, one open and one closed, which is the distinction with no class to read:
        // an open board offers `…/close` and a closed one offers `…/open`. `r##` because the
        // template's own `href="#"` would close an `r#` literal.
        r##"<div class="milestone-list">
        <li class="milestone-card">
          <h3><a class="muted tw-break-anywhere" href="/fjotest/r/projects/3">Roadmap</a></h3>
          <a class="link-action flex-text-inline" href data-url="/fjotest/r/projects/3/close">Close</a>
          <a class="delete-button" href="#" data-url="/fjotest/r/projects/3/delete">Delete</a>
        </li>
        <li class="milestone-card">
          <h3><a class="muted tw-break-anywhere" href="/fjotest/r/projects/4">Ship &amp; tell</a></h3>
          <a class="link-action flex-text-inline" href data-url="/fjotest/r/projects/4/open">Open</a>
        </li>
        </div>"##
            .to_owned()
    }

    #[test]
    fn the_index_yields_each_board_with_its_id_and_state() {
        let got = parse_index(&index_page()).expect("parses");
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(
            got[0],
            ProjectRef { id: ProjectId::new(3), title: "Roadmap".to_owned(), closed: false }
        );
        assert_eq!(got[1].id, ProjectId::new(4));
        // Entity-decoded here too.
        assert_eq!(got[1].title, "Ship & tell");
        // It offers `/open`, so it is currently closed.
        assert!(got[1].closed, "a board offering /open must be reported as closed");
    }

    /// Bug this prevents: the `milestone-card` class is shared with the milestone list, so a
    /// page with a card that is not a board must not produce a phantom entry.
    #[test]
    fn a_card_that_is_not_a_board_is_skipped_rather_than_invented() {
        let html = r##"<div class="milestone-list"><li class="milestone-card">
            <a href="/fjotest/r/milestones/1">1.0</a></li></div>"##;
        assert_eq!(parse_index(html).expect("parses").len(), 0);
    }

    /// Bug this prevents: a page that is not the index, or one of a Forgejo that builds it another
    /// way, read as a repository without boards: `create` would make a second one of a title.
    #[test]
    fn a_page_without_the_list_is_an_error_and_an_empty_list_is_not() {
        let none = r#"<div class="milestone-list"></div>"#;
        assert_eq!(parse_index(none).expect("parses").len(), 0);
        for html in ["", "<html><body>down for maintenance</body></html>"] {
            let err = parse_index(html).expect_err("not the index");
            assert!(err.to_string().contains("could not find the list of boards"), "{err}");
        }
    }

    /// `templates/repo/issue/view_content/sidebar/projects.tmpl` for an issue on a board. The menu
    /// before it lists every board there is, which must not be read as the one it is on.
    fn sidebar(selected: &str) -> String {
        format!(
            r#"<div data-issue-id="70"></div><div class="ui jump select-project dropdown"></div>
            <div class="menu"><a class="item muted sidebar-item-link" data-id="9"
                data-href="/o/r/projects/9"><svg></svg>Other</a></div>
            <div class="ui select-project list"><span class="no-select item">None yet</span>
            <div class="selected">{selected}</div></div>
            <a class="item muted sidebar-item-link" href="/o/r/milestone/5">1.0</a>"#
        )
    }

    #[test]
    fn the_board_an_issue_is_on_is_the_selected_one() {
        let on = r#"<a class="item muted sidebar-item-link" href="/o/-/projects/7">
            <svg class="svg"><path d="M1"/></svg>Ship &amp; tell
            </a>"#;
        let got = parse_issue_board(&sidebar(on)).expect("parses");
        assert_eq!(got, Some((ProjectId::new(7), "Ship & tell".to_owned())));
        assert_eq!(parse_issue_board(&sidebar("")).expect("parses"), None);
        // A repository with no boards to be on, and none of its owner's.
        assert_eq!(parse_issue_board(r#"<div data-issue-id="70"></div>"#).expect("parses"), None);
        // Another page, and a sidebar that says it in another way.
        let err = parse_issue_board("<html></html>").expect_err("not an issue");
        assert!(err.to_string().contains("the issue's id"), "{err}");
        for changed in [ISSUE_BOARD, ISSUE_BOARD_SELECTED] {
            let err = parse_issue_board(&sidebar(on).replace(changed, "<div>")).expect_err(changed);
            assert!(err.to_string().contains("the board the issue is on"), "{err}");
        }
    }

    /// Bug this prevents: an edit of the title sending the description back changed, since the
    /// form replaces every field.
    #[test]
    fn the_edit_form_is_read_as_it_will_be_sent_back() {
        let html = r#"<input type="hidden" name="redirect" value="">
            <input name="title" placeholder="Title" value="Q1 &amp; &#34;Q2&#34;" autofocus required>
            <textarea name="content" placeholder="Description">  one &lt;b&gt;
two
</textarea>
            <input type="hidden" name="card_type" value="text_only">"#;
        let want = Form {
            title: "Q1 & \"Q2\"".to_owned(),
            description: "  one <b>\ntwo\n".to_owned(),
            card_type: "text_only".to_owned(),
        };
        assert_eq!(parse_form(html).expect("parses"), want);
        let err = parse_form("<html></html>").expect_err("not a form");
        assert!(err.to_string().contains("the title in the edit form"), "{err}");
    }

    /// The default column is the one WITHOUT a "set as default" action, which is the only way
    /// the template says so. Getting this backwards would let `column delete` send a request
    /// Forgejo answers with an unexplained 500.
    #[test]
    fn the_default_column_is_the_one_the_template_offers_no_default_action_for() {
        let html = include_str!("../../../tests/fixtures/projects/view-16.0.5.html");
        let board = parse_board(ProjectId::new(1), html).expect("parses");
        let defaults: Vec<&str> =
            board.columns.iter().filter(|c| c.default).map(|c| c.title.as_str()).collect();
        assert_eq!(defaults, ["Backlog"], "exactly one column is the default");
    }

    /// Absence of a colour and an unreadable colour are different, and only the first is normal.
    #[test]
    fn a_colour_is_read_only_when_the_template_set_one() {
        assert_eq!(
            colour_of(
                r#" style="background: #1f883d !important; color: #fff !important" data-id="5""#
            ),
            Some("#1f883d".to_owned())
        );
        assert_eq!(colour_of(r#" data-id="1" data-sorting="0""#), None);
        assert_eq!(colour_of(r#" style="color: #fff""#), None);
    }

    /// Bug this prevents: `project view` failing on a board just made without `--from-template`,
    /// for want of an id the page carries only on its columns.
    #[test]
    fn a_board_with_no_columns_is_read_as_empty() {
        let html = format!("{TITLE_OPEN}New board</h2><div id=\"project-board\"></div>");
        let board = parse_board(ProjectId::new(7), &html).expect("parses");
        assert_eq!((board.id, board.title.as_str()), (ProjectId::new(7), "New board"));
        assert!(board.columns.is_empty());
    }

    /// A page that is not a board fails with advice, rather than yielding an empty board that a
    /// user would read as "this board has nothing on it".
    #[test]
    fn a_page_that_is_not_a_board_is_an_error_not_an_empty_board() {
        let titled = parse_board(ProjectId::new(1), &format!("{TITLE_OPEN}Q1</h2><p>else</p>"));
        assert!(titled.expect_err("refuses").to_string().contains("the board's columns"));
        let err = parse_board(ProjectId::new(1), "<html><body>signed out</body></html>")
            .expect_err("refuses");
        let msg = err.to_string();
        let verified = forgejo_core::web::VERIFIED_AGAINST;
        assert!(msg.contains(verified), "the error should name the verified version: {msg}");
    }
}
