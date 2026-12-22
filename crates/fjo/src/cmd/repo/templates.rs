//! `fjo repo license|gitignore|label-set list|view` — the templates `repo create` can seed a
//! repository from.
//!
//! `repo create --license MIT --gitignore Rust --label-set Default` names templates the
//! instance ships, and before these commands the only way to learn their names was
//! `fjo raw misc list-license-templates`. They live under `repo` because that is where the
//! names are consumed, and none of them needs a repository: they read the instance's own
//! catalogue, so they work outside a checkout.
//!
//! The list routes are not paged: each answers the whole catalogue in one response, and all of it
//! is shown, so a `| grep` finds a name wherever it stands. Only `--limit` or `--page` narrows it
//! ([`support::Window::whole`]).

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::fields as f;
use forgejo_core::Result;
use forgejo_core::error::Resource;
use forgejo_model::LabelTemplate;
use serde::Serialize;

use crate::cmd::support::render::{self, YesNo};
use crate::cmd::support::{self, Emit, FieldTable, Shown};
use crate::global::GlobalOpts;
use crate::output::{FieldKind, FieldSpec, Term};
use crate::runtime::Runtime;

#[derive(Debug, Subcommand)]
pub enum LicenseCmd {
    /// List the licences the instance offers
    #[command(long_about = "\
List the licence templates the instance offers, by key and name.

The key is what `fjo repo create --license` takes.

  fjo repo license list
  fjo repo license list --json key | jq -r '.[].key'")]
    List,
    /// Print a licence's text
    #[command(long_about = "\
Print a licence's text, verbatim, so it can be redirected into a file.

  fjo repo license view MIT > LICENSE
  fjo repo license view Apache-2.0 --json name,url")]
    View(KeyArgs),
}

#[derive(Debug, Subcommand)]
pub enum GitignoreCmd {
    /// List the .gitignore templates the instance offers
    #[command(long_about = "\
List the .gitignore templates the instance offers.

The name is what `fjo repo create --gitignore` takes.

  fjo repo gitignore list
  fjo repo gitignore list | grep -i rust")]
    List,
    /// Print a .gitignore template
    #[command(long_about = "\
Print a .gitignore template, verbatim, so it can be redirected into a file.

  fjo repo gitignore view Rust >> .gitignore")]
    View(NameArgs),
}

#[derive(Debug, Subcommand)]
pub enum LabelSetCmd {
    /// List the label sets the instance offers
    #[command(long_about = "\
List the label sets the instance offers.

The name is what `fjo repo create --label-set` takes.

  fjo repo label-set list")]
    List,
    /// Show the labels a label set holds
    #[command(long_about = "\
Show the labels a label set holds: name, colour, whether it is exclusive, and its description.

  fjo repo label-set view Default
  fjo repo label-set view Advanced --json name,color")]
    View(NameArgs),
}

#[derive(Debug, ClapArgs)]
pub struct KeyArgs {
    /// The licence key, as `fjo repo license list` prints it (`MIT`, `Apache-2.0`)
    #[arg(value_name = "KEY")]
    pub key: String,
}

#[derive(Debug, ClapArgs)]
pub struct NameArgs {
    /// The template's name, as `list` prints it
    #[arg(value_name = "NAME")]
    pub name: String,
}

/// One `{"name": …}` object per entry: the gitignore and label-set routes answer bare strings,
/// and `--json`/`--csv` need named fields.
pub(crate) const NAME_FIELDS: &[FieldSpec] =
    &[FieldSpec { name: "name", kind: FieldKind::Str, doc: "the template's name" }];

/// An entry of a catalogue the API answers as bare strings.
#[derive(Debug, Serialize)]
struct Named {
    name: String,
}

impl LicenseCmd {
    pub(crate) fn fields(&self) -> FieldTable {
        match self {
            Self::List => FieldTable::Model(f::FIELDS_LICENSES_TEMPLATE_LIST_ENTRY),
            Self::View(_) => FieldTable::Model(f::FIELDS_LICENSE_TEMPLATE_INFO),
        }
    }
}

impl GitignoreCmd {
    pub(crate) fn fields(&self) -> FieldTable {
        match self {
            Self::List => FieldTable::Local(NAME_FIELDS),
            Self::View(_) => FieldTable::Model(f::FIELDS_GITIGNORE_TEMPLATE_INFO),
        }
    }
}

impl LabelSetCmd {
    pub(crate) fn fields(&self) -> FieldTable {
        match self {
            Self::List => FieldTable::Local(NAME_FIELDS),
            Self::View(_) => FieldTable::Model(f::FIELDS_LABEL_TEMPLATE),
        }
    }
}

/// The kinds of template, for the not-found error and the hint that names the list command.
#[derive(Debug, Clone, Copy)]
enum Kind {
    License,
    Gitignore,
    LabelSet,
}

impl Kind {
    fn resource(self) -> Resource {
        Resource::Other(match self {
            Self::License => "licence template",
            Self::Gitignore => "gitignore template",
            Self::LabelSet => "label set",
        })
    }

    /// The command that lists the names this kind takes.
    fn list_command(self) -> forgejo_core::error::render::Command {
        support::command(match self {
            Self::License => "repo license list",
            Self::Gitignore => "repo gitignore list",
            Self::LabelSet => "repo label-set list",
        })
    }

    /// A 404 for the name the user typed, pointing at the list that holds the right names.
    fn missing(self, err: forgejo_core::Error, name: &str) -> forgejo_core::Error {
        if !err.is_not_found() {
            return err;
        }
        err.retarget_not_found(self.resource(), name, None)
            .with_hint(format!("list them with `{}`", self.list_command()))
    }
}

pub(crate) async fn run_license(
    rt: &Runtime,
    globals: &GlobalOpts,
    cmd: &LicenseCmd,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    match cmd {
        LicenseCmd::List => {
            let all = api.misc().list_license_templates().await?;
            let found = support::Window::whole(globals).of_whole(all);
            emit.list(&found.items, found.counted("licences"), |t| {
                t.headers(["KEY", "NAME"]);
                for l in &found.items {
                    t.row([l.key.clone(), l.name.clone()]);
                }
            })
        }
        LicenseCmd::View(a) => {
            let info = api
                .misc()
                .get_license_template_info(&a.key)
                .await
                .map_err(|e| Kind::License.missing(e, &a.key))?;
            emit.one_text(&info, |_| info.body.clone())
        }
    }
}

pub(crate) async fn run_gitignore(
    rt: &Runtime,
    globals: &GlobalOpts,
    cmd: &GitignoreCmd,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    match cmd {
        GitignoreCmd::List => names(
            emit,
            support::Window::whole(globals),
            api.misc().list_gitignores_templates().await?,
            "templates",
        ),
        GitignoreCmd::View(a) => {
            let info = api
                .misc()
                .get_gitignore_template_info(&a.name)
                .await
                .map_err(|e| Kind::Gitignore.missing(e, &a.name))?;
            emit.one_text(&info, |_| info.source.clone())
        }
    }
}

pub(crate) async fn run_label_set(
    rt: &Runtime,
    globals: &GlobalOpts,
    cmd: &LabelSetCmd,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    match cmd {
        LabelSetCmd::List => names(
            emit,
            support::Window::whole(globals),
            api.misc().list_label_templates().await?,
            "label sets",
        ),
        LabelSetCmd::View(a) => {
            let labels = api
                .misc()
                .get_label_template_info(&a.name)
                .await
                .map_err(|e| Kind::LabelSet.missing(e, &a.name))?;
            let shown =
                Shown::counted("labels").when_empty(format!("label set {} is empty", a.name));
            let term = *emit.term();
            emit.list(&labels, shown, |t| label_rows(t, &term, &labels))
        }
    }
}

/// A catalogue of bare names, as `{"name": …}` rows under `--json` and a NAME column otherwise.
pub(super) fn names(
    emit: &mut Emit,
    window: support::Window,
    all: Vec<String>,
    noun: &'static str,
) -> Result<()> {
    let all: Vec<Named> = all.into_iter().map(|name| Named { name }).collect();
    let found = window.of_whole(all);
    emit.list(&found.items, found.counted(noun), |t| {
        t.headers(["NAME"]);
        for n in &found.items {
            t.row([n.name.clone()]);
        }
    })
}

fn label_rows(t: &mut crate::output::Table, term: &Term, labels: &[LabelTemplate]) {
    t.headers(["NAME", "COLOR", "EXCLUSIVE", "DESCRIPTION"]);
    for l in labels {
        t.row([
            render::chip(term, &l.name, &l.color),
            l.color.clone(),
            render::yes_no(l.exclusive, YesNo::YesBlank).to_owned(),
            l.description.clone(),
        ]);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::context::git::FakeGit;
    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing as t;

    const LICENSES: &str = r#"[{"key":"MIT","name":"MIT License","url":"https://forge.test/api/v1/licenses/MIT"},{"key":"Apache-2.0","name":"Apache License 2.0","url":"u"},{"key":"0BSD","name":"BSD Zero Clause License","url":"u"}]"#;
    const MIT: &str = r#"{"key":"MIT","name":"MIT License","url":"u","implementation":"","body":"MIT License\n\nPermission is hereby granted, free of charge…\n"}"#;
    const DEFAULT_SET: &str = r##"[{"name":"Kind/Bug","color":"ee0701","exclusive":true,"description":"Something is not working"},{"name":"Priority/Low","color":"#00ff00","exclusive":false,"description":""}]"##;

    fn fake() -> Arc<FakeTransport> {
        let fake = t::on(t::transport(), "GET", "/api/v1/licenses", Canned::json(200, LICENSES));
        let fake = t::on(fake, "GET", "/api/v1/licenses/MIT", Canned::json(200, MIT));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/licenses/nope",
            Canned::json(404, r#"{"message":"license not found"}"#),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/gitignore/templates",
            Canned::json(200, r#"["Go","Rust"]"#),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/gitignore/templates/Rust",
            Canned::json(200, r#"{"name":"Rust","source":"/target\n"}"#),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/label/templates",
            Canned::json(200, r#"["Advanced","Default"]"#),
        );
        let fake =
            t::on(fake, "GET", "/api/v1/label/templates/Default", Canned::json(200, DEFAULT_SET));
        Arc::new(fake)
    }

    fn run(argv: &[&str]) -> (forgejo_core::Result<()>, String) {
        t::run_captured(argv, fake(), FakeGit::not_a_repo)
    }

    /// The catalogue arrives whole; `-L` and `--page` slice it.
    #[test]
    fn a_limit_narrows_the_catalogue() {
        let (r, out) = run(&["repo", "license", "list", "-L", "2"]);
        r.unwrap();
        assert_eq!(out, "MIT\tMIT License\nApache-2.0\tApache License 2.0\n");
        let (r, out) = run(&["repo", "license", "list", "-L", "2", "--page", "2"]);
        r.unwrap();
        assert_eq!(out, "0BSD\tBSD Zero Clause License\n");

        let (r, out) = run(&["repo", "license", "list", "--page", "9", "--json", "key"]);
        r.unwrap();
        assert_eq!(out.trim(), "[]");
    }

    /// Bug this prevents: `gitignore list | grep` missing a template that is past the thirtieth.
    #[test]
    fn a_catalogue_is_listed_whole() {
        let all: Vec<String> = (0..75).map(|n| format!("T{n}")).collect();
        let all = Canned::json(200, serde_json::to_string(&all).unwrap());
        let fake = t::on(t::transport(), "GET", "/api/v1/gitignore/templates", all);
        let (r, out) =
            t::run_captured(&["repo", "gitignore", "list"], Arc::new(fake), FakeGit::not_a_repo);
        r.unwrap();
        assert_eq!(out.lines().count(), 75);
    }

    /// `fjo repo license view MIT > LICENSE` writes the licence and nothing else.
    #[test]
    fn license_view_prints_the_body_verbatim() {
        let (r, out) = run(&["repo", "license", "view", "MIT"]);
        r.unwrap();
        assert_eq!(out, "MIT License\n\nPermission is hereby granted, free of charge…\n");
    }

    #[test]
    fn gitignore_list_json_names_each_entry() {
        let (r, out) = run(&["repo", "gitignore", "list", "--json", "name"]);
        r.unwrap();
        assert_eq!(out.trim(), r#"[{"name":"Go"},{"name":"Rust"}]"#);
    }

    #[test]
    fn gitignore_view_prints_the_source() {
        let (r, out) = run(&["repo", "gitignore", "view", "Rust"]);
        r.unwrap();
        assert_eq!(out, "/target\n");
    }

    #[test]
    fn label_set_view_renders_chips() {
        let mut term = Term::tty(100);
        term.color = true;
        let labels: Vec<LabelTemplate> = serde_json::from_str(DEFAULT_SET).unwrap();
        let mut table = crate::output::Table::new(&term);
        label_rows(&mut table, &term, &labels);
        let shown = table.render_to_string();
        assert!(shown.contains("\u{1b}[38;2;238;7;1mKind/Bug"), "{shown:?}");
        assert!(shown.contains("yes"), "{shown}");

        let (r, out) = run(&["repo", "label-set", "view", "Default"]);
        r.unwrap();
        insta::assert_snapshot!(out, @r"
        Kind/Bug	ee0701	yes	Something is not working
        Priority/Low	#00ff00		
        ");
    }

    /// None of these reads a repository, so a directory that is not a checkout is no obstacle.
    #[test]
    fn templates_need_no_checkout() {
        for argv in [
            &["repo", "license", "list"][..],
            &["repo", "gitignore", "list"],
            &["repo", "label-set", "list"],
            &["repo", "label-set", "view", "Default", "--json", "name"],
        ] {
            let (r, out) = run(argv);
            r.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert!(!out.is_empty(), "{argv:?}");
        }
    }

    #[test]
    fn an_unknown_licence_names_the_list_command() {
        let (r, _) = run(&["repo", "license", "view", "nope"]);
        let err = r.unwrap_err();
        assert_eq!(err.exit_code(), 5, "{err}");
        let text = format!("{err:?} {err}");
        assert!(text.contains("nope"), "{text}");
        assert!(text.contains("fjo repo license list --host forge.test"), "{text}");
    }
}
