//! `fjo issue template list|view`, and what `issue create -T` needs of a template.
//!
//! Forgejo reads templates from the default branch and leaves out a file it cannot read, without a
//! word. The repository's `config.yaml` beside them (no blank issues, links to go to instead) binds
//! its page and not the API, so `list` says what is in it.

use clap::Subcommand;
use forgejo_core::error::{Error, Resource, Result};
use forgejo_model::{IssueConfig, IssueTemplate};

use super::form::{Answer, Form, Question, What};
use super::shared::Cx;
use crate::cmd::support::interact::{self, Holds, Needed};
use crate::cmd::support::resolve::{Matching, Miss, pick};
use crate::cmd::support::{self, Ext, Interact, Window};
use crate::global::GlobalOpts;

#[derive(Debug, Subcommand)]
pub enum TemplateCmd {
    /// List the issue templates of a repository
    #[command(long_about = "\
List the issue templates of a repository, as they are on its default branch.

Forgejo leaves out a template it cannot read. What the repository's config.yaml
says about new issues is printed to stderr: that it wants no blank ones, and
where else to go with what.

  fjo issue template list
  fjo issue template list --json name,file_name,labels")]
    List,
    /// Print an issue template, a form as text to fill in
    #[command(long_about = "\
Print an issue template: its text, or a form as text to fill in.

The form starts each field with a comment that names it. Write the answer below
the comment, or put an x in the box of an option, and leave the comments as they
are.

  fjo issue template view 'Bug report' > bug.md
  fjo issue create --title 'It broke' -T 'Bug report' -F bug.md
  fjo issue template view bug.yaml --json body")]
    View {
        /// The template's name, or its file name
        #[arg(value_name = "NAME")]
        name: String,
    },
}

pub(super) async fn run(cx: &mut Cx, globals: &GlobalOpts, cmd: &TemplateCmd) -> Result<()> {
    match cmd {
        TemplateCmd::List => list(cx, globals).await,
        TemplateCmd::View { name } => {
            let found = named(cx, name).await?.map_err(|said| missing(cx, name, said))?;
            cx.emit.one_text(&found, |_| match Form::of(&found) {
                Some(form) => form.blank(),
                None => found.content.clone(),
            })
        }
    }
}

async fn list(cx: &mut Cx, globals: &GlobalOpts) -> Result<()> {
    let repo = cx.api.repo();
    let (owner, name) = (cx.owner()?, cx.name()?);
    let asked = futures::join!(
        repo.get_issue_templates(owner, name),
        repo.get_issue_config(owner, name),
        repo.validate_issue_config(owner, name)
    );
    let all = Window::whole(globals).of_whole(asked.0?);
    // The templates are what was asked for, and are there without it.
    if let (Ok(config), Ok(checked)) = (asked.1, asked.2) {
        let wrong = (!checked.valid).then_some(checked.message.as_str());
        for note in about(&config, wrong) {
            support::warn(&note);
        }
    }
    cx.emit.list(&all.items, all.counted("issue templates"), |t| {
        t.headers(["NAME", "ABOUT", "KIND", "LABELS", "FILE"]);
        for template in &all.items {
            t.row([
                template.name.clone(),
                template.about.clone(),
                if is_form(template) { "form" } else { "text" }.to_owned(),
                template.labels.join(", "),
                template.file_name.clone(),
            ]);
        }
    })
}

/// What `config` says about new issues. A file with a mistake in it (`wrong`) Forgejo reads as if
/// it were not there.
fn about(config: &IssueConfig, wrong: Option<&str>) -> Vec<String> {
    if let Some(wrong) = wrong {
        return vec![format!(
            "note: Forgejo passes over the config.yaml of the templates, which has a mistake in \
             it: {wrong}"
        )];
    }
    let mut notes = Vec::new();
    if !config.blank_issues_enabled {
        notes.push(
            "note: the repository wants no issue without a template; its page offers none"
                .to_owned(),
        );
    }
    let link = |l: &forgejo_model::IssueConfigContactLink| {
        format!("note: {}: {} ({})", l.name, l.about, l.url)
    };
    notes.extend(config.contact_links.iter().map(link));
    notes
}

/// A YAML template, which Forgejo's page shows as a form of its own fields.
pub(super) fn is_form(template: &IssueTemplate) -> bool {
    [".yaml", ".yml"].iter().any(|end| template.file_name.ends_with(end))
}

/// The template called `name`: by the name the web UI shows, else by its path, else by the last part
/// of that (`bug.md`). The inner error is what to say when there is none.
pub(super) async fn named(
    cx: &Cx,
    name: &str,
) -> Result<std::result::Result<IssueTemplate, String>> {
    let templates = cx.api.repo().get_issue_templates(cx.owner()?, cx.name()?).await?;
    let by = |key: fn(&IssueTemplate) -> &str| pick(&templates, name, key, Matching::IgnoreCase);
    let keys: [fn(&IssueTemplate) -> &str; 2] =
        [|t| t.file_name.as_str(), |t| t.file_name.rsplit('/').next().unwrap_or_default()];
    let mut hit = by(|t| t.name.as_str());
    for key in keys {
        if matches!(hit, Err(Miss::None { .. })) {
            hit = by(key);
        }
    }
    Ok(match hit {
        Ok(t) => Ok(t.clone()),
        Err(Miss::None { .. }) => {
            let mut names: Vec<&str> = templates.iter().map(|t| t.name.as_str()).collect();
            names.sort_unstable();
            Err(format!(
                "{} has no issue template called {name:?}; it has: {}",
                cx.repo()?,
                if names.is_empty() { "none".to_owned() } else { names.join(", ") }
            ))
        }
        Err(Miss::Ambiguous { hits }) => {
            return Err(support::usage(format!(
                "{} has {} issue templates called {name:?} ({}); pass the file name of one",
                cx.repo()?,
                hits.len(),
                hits.iter().map(|t| t.file_name.as_str()).collect::<Vec<_>>().join(", ")
            )));
        }
    })
}

fn missing(cx: &Cx, name: &str, said: String) -> Error {
    match cx.repo() {
        Ok(repo) => {
            support::not_found(Resource::Other("issue template"), name, repo).with_advice(said)
        }
        Err(e) => e,
    }
}

/// Why no issue is made from `form`, the template called `name`, where nobody can be asked.
pub(super) fn not_filled_in(cx: &Cx, name: &str, form: &Form) -> Error {
    let fields = match form.required().as_slice() {
        [] => String::new(),
        [one] => format!(", and {one:?} has to be filled in"),
        all => {
            let named: Vec<String> = all.iter().map(|label| format!("{label:?}")).collect();
            format!(", and {} have to be filled in", named.join(", "))
        }
    };
    let view = cx.command("issue template view").operand(name);
    support::usage(format!(
        "the issue template {name:?} is a form{fields}. `{view}` prints it as text: fill that in, \
         and pass the file with -F; or write it in the editor with -e"
    ))
}

/// The value a field is after, for an error.
const FIELD: Needed<'static> = Needed::Value("an answer for the form");

/// Typed alone, it opens the editor.
const EDITOR: &str = "e";

/// Ask one field of a form on the terminal.
pub(super) fn prompt(interact: &Interact, field: &Question<'_>) -> Result<Answer> {
    let (label, help) = (field.label.as_str(), field.help.as_deref());
    let given = |default: &'_ str| Some(default.to_owned()).filter(|d| !d.is_empty());
    Ok(match &field.what {
        What::Say(words) => {
            support::warn(words);
            Answer::Text(String::new())
        }
        What::Line { default } => {
            Answer::Text(interact::ask_with_help(FIELD, label, given(default).as_deref(), help)?)
        }
        What::Text { default } => {
            // Of a text with several lines a prompt would show the first.
            let one = given(default).filter(|text| !text.trim_end().contains('\n'));
            let how = match one.is_none() && !default.trim().is_empty() {
                true => format!(
                    "one line, {EDITOR} for the editor, or nothing to keep the {} lines the form \
                     starts with",
                    default.trim_end().lines().count()
                ),
                false => format!("one line, or {EDITOR} for the editor"),
            };
            let help = help.map_or(how.clone(), |help| format!("{help}; {how}"));
            let said = interact::ask_with_help(FIELD, label, one.as_deref(), Some(&help))?;
            Answer::Text(match said.trim() {
                EDITOR => interact.edit(default, Ext::Markdown, Holds::Body)?,
                "" => (*default).to_owned(),
                _ => said,
            })
        }
        What::One { options, start } => {
            Answer::Picked(vec![interact::select_from(FIELD, label, options, *start, help)?])
        }
        What::Many { options, on } => {
            // A help line takes the place of the one that tells the keys.
            let help = help.map(|help| format!("{help}; space to pick, enter when done"));
            Answer::Picked(interact::select_many(FIELD, label, options, on, help.as_deref())?)
        }
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;
    use serde_json::{Value, json};

    use crate::cmd::support::testing as t;

    const REPO: &str = "/api/v1/repos/o/r";

    fn templates() -> Value {
        json!([
            {"name": "Idea", "about": "An idea", "title": "idea: ", "labels": ["wish", "gone"],
             "content": "What is it?\n", "file_name": ".forgejo/ISSUE_TEMPLATE/idea.md"},
            {"name": "Plan", "title": "plan", "labels": ["Wish", "p/low", "p/high"],
             "content": "x", "ref": "refs/heads/next", "file_name": "plan.md"},
            {"name": "Bug", "about": "A bug", "title": "bug: ", "labels": null, "content": "",
             "file_name": ".forgejo/ISSUE_TEMPLATE/bug.yaml", "body": [
                {"type": "input", "id": "v", "validations": {"required": true},
                 "attributes": {"label": "Version"}}]}
        ])
    }

    fn server(config: Value, checked: Value) -> Arc<FakeTransport> {
        server_with(config, checked, 404)
    }

    /// [`server`], which answers `next` for the branch that the template "Plan" names.
    fn server_with(config: Value, checked: Value, next: u16) -> Arc<FakeTransport> {
        let on = |fake, method, rest: &str, code, body: Value| {
            t::on(fake, method, &format!("{REPO}{rest}"), Canned::json(code, body.to_string()))
        };
        let fake = on(t::transport(), "GET", "/issue_templates", 200, templates());
        let fake = on(fake, "GET", "/issue_config", 200, config);
        let fake = on(fake, "GET", "/branches/next", next, json!({"name": "next"}));
        let fake = on(fake, "GET", "/issue_config/validate", 200, checked);
        let labels = t::one_page(
            r#"[{"id": 7, "name": "wish"}, {"id": 8, "name": "p/low", "exclusive": true},
                {"id": 9, "name": "p/high", "exclusive": true}, {"id": 10, "name": "WISH"}]"#,
        );
        let fake = t::on(fake, "GET", &format!("{REPO}/labels"), labels);
        let none = Canned::json(404, r#"{"message": "no such organization"}"#);
        let fake = t::on(fake, "GET", "/api/v1/orgs/o/labels", none);
        let made =
            json!({"number": 4, "title": "t", "html_url": "https://forge.test/o/r/issues/4"});
        Arc::new(on(fake, "POST", "/issues", 201, made))
    }

    fn plain() -> Arc<FakeTransport> {
        server(json!({"blank_issues_enabled": true}), json!({"valid": true}))
    }

    #[test]
    fn the_listing_says_what_the_repository_wants_of_new_issues() {
        let config = json!({
            "blank_issues_enabled": false,
            "contact_links": [{"name": "Chat", "about": "Ask here", "url": "https://chat.test"}],
        });
        let argv = ["issue", "template", "list", "-R", "o/r", "--jq", ".[].name"];
        let said = t::run_both(&argv, &server(config, json!({"valid": true})), t::checkout);
        said.result.unwrap();
        assert_eq!(said.out, "Idea\nPlan\nBug\n");
        assert!(said.err.contains("no issue without a template"), "{}", said.err);
        assert!(said.err.contains("Chat: Ask here (https://chat.test)"), "{}", said.err);

        let broken = json!({"valid": false, "message": "contact_link at position 1"});
        let fake = server(json!({"blank_issues_enabled": true}), broken);
        let said = t::run_both(&argv, &fake, t::checkout);
        assert!(said.err.contains("a mistake in it: contact_link at"), "{}", said.err);
    }

    #[test]
    fn every_leaf_in_every_output_mode() {
        insta::assert_snapshot!(t::output_report(
            &[
                &["issue", "template", "list"],
                &["issue", "template", "list", "--json", "name,labels"],
                &["issue", "template", "list", "--json"],
                &["issue", "template", "view", "bug"],
                &["issue", "template", "view", "bug", "--jq", ".body[0].id"],
            ],
            &plain(),
            t::checkout,
        ));
    }

    #[test]
    fn a_template_is_shown_by_name_path_or_file() {
        let view = |name: &str| {
            t::run_captured(&["issue", "template", "view", name, "-R", "o/r"], plain(), t::checkout)
        };
        for name in ["idea", "idea.md", ".forgejo/ISSUE_TEMPLATE/idea.md"] {
            let (result, out) = view(name);
            result.unwrap();
            assert_eq!(out, "What is it?\n", "{name}");
        }
        assert_eq!(view("bug.yaml").1, "<!-- fjo-field v: Version (required) -->\n\n");
        let e = view("nope").0.unwrap_err();
        let said = forgejo_core::error::render::render(&e, Default::default());
        assert_eq!(e.exit_code(), 5);
        assert!(said.contains("it has: Bug, Idea, Plan"), "{said}");
    }

    /// `fjo issue create -R o/r <argv>`: how it ended, and the issue that was sent.
    fn create(argv: &[&str]) -> (t::Said, Option<Value>) {
        let fake = plain();
        let argv = [&["issue", "create", "-R", "o/r"], argv].concat();
        let said = t::run_both(&argv, &fake, t::checkout);
        let path = format!("{REPO}/issues");
        let sent = !t::calls(&fake, "POST", &path).is_empty();
        (said, sent.then(|| t::body(&fake, "POST", &path)))
    }

    /// Bug this prevents: an issue with no body made from a form, whose text the API has in its
    /// fields and not in `content`.
    #[test]
    fn a_form_is_never_sent_unfilled() {
        let (said, sent) = create(&["-T", "bug", "--title", "x"]);
        let e = said.result.unwrap_err();
        assert_eq!((e.exit_code(), sent), (2, None), "{e}");
        assert!(e.to_string().contains("\"Version\" has to be filled in"), "{e}");
        assert!(e.to_string().contains("issue template view bug"), "{e}");
        let (said, sent) = create(&["-T", "bug", "-b", "<!-- fjo-field v: Version -->\n"]);
        assert_eq!((said.result.unwrap_err().exit_code(), sent), (2, None));
        // Without its template the comments would be the issue.
        let (said, sent) = create(&["--title", "x", "-b", "<!-- fjo-field v: Version -->\n1"]);
        let e = said.result.unwrap_err();
        assert!(sent.is_none() && e.to_string().contains("with -T"), "{e}");
        // One that is about such a form is an issue like any other.
        let about = "It prints:\n```\n<!-- fjo-field v: Version -->\n```";
        let (said, sent) = create(&["--title", "x", "-b", about]);
        said.result.unwrap();
        assert_eq!(sent.expect("an issue")["body"], about);
    }

    #[test]
    fn a_form_filled_in_is_sent_as_the_page_writes_it() {
        let (said, sent) = create(&["-T", "bug", "-b", "<!-- fjo-field v: Version -->\n1.2\n"]);
        said.result.unwrap();
        let sent = sent.expect("an issue");
        assert_eq!(sent["body"], "### Version\n\n1.2\n\n");
        assert_eq!(sent["title"], "bug: ");
        // A text of one's own is sent as it is.
        let (said, sent) = create(&["-T", "bug", "-b", "just this"]);
        said.result.unwrap();
        assert_eq!(sent.expect("an issue")["body"], "just this");
    }

    /// Bug this prevents: no issue at all, because a template names a label that was deleted. The
    /// page leaves it out. One that was typed is still an error.
    #[test]
    fn a_label_of_the_template_that_is_gone_is_left_out() {
        let (said, sent) = create(&["-T", "idea", "--title", "x"]);
        said.result.unwrap();
        assert_eq!(sent.expect("an issue")["labels"], json!([7]));
        assert!(said.err.contains("goes without: gone"), "{}", said.err);
        let (said, sent) = create(&["-T", "idea", "--title", "x", "-l", "gone"]);
        assert_eq!((said.result.unwrap_err().exit_code(), sent), (2, None));
    }

    /// Bug this prevents: no issue from a template whose labels are two of one name or of one scope,
    /// or whose branch is gone, about which whoever files the issue can do nothing.
    #[test]
    fn what_only_the_template_asks_for_never_stops_the_issue() {
        let (said, sent) = create(&["-T", "plan"]);
        said.result.unwrap();
        let sent = sent.expect("an issue");
        assert_eq!((&sent["labels"], &sent["ref"]), (&json!([7, 9]), &Value::Null));
        assert!(said.err.contains("p/low: another label of its scope"), "{}", said.err);
        assert!(said.err.contains("refs/heads/next, which is not there"), "{}", said.err);
        // A label that was typed comes before the template's.
        let (said, sent) = create(&["-T", "plan", "-l", "p/low"]);
        said.result.unwrap();
        assert_eq!(sent.expect("an issue")["labels"], json!([8, 7]));
        assert!(said.err.contains("p/high: another label of its scope"), "{}", said.err);

        let fake = server_with(json!({}), json!({"valid": true}), 200);
        let argv = ["issue", "create", "-R", "o/r", "-T", "plan"];
        t::run_both(&argv, &fake, t::checkout).result.unwrap();
        assert_eq!(t::body(&fake, "POST", &format!("{REPO}/issues"))["ref"], "refs/heads/next");
    }
}
