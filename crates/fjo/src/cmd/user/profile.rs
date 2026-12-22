//! `fjo user edit`: your own profile and preferences, through `PATCH /user/settings`.
//!
//! # What Forgejo takes without a word
//!
//! The text fields are checked by the server (a length each, and an address for the website). The
//! preferences are not: any theme, language or diff view is stored and answered with a `200`. A
//! theme the instance does not have is replaced by its default whenever the account is read, so
//! one that was asked for is read back. A language is only looked up when a page is drawn, and no
//! route lists the ones there are, so its shape is all that can be checked. The diff views are
//! the two the pages know.

use clap::{Args as ClapArgs, ValueEnum};
use forgejo_client::Api;
use forgejo_core::error::{Error, Result};
use forgejo_model::{UserSettings, UserSettingsOptions};

use crate::args::{Refusal, Switch};
use crate::cmd::support::steps::Steps;
use crate::cmd::support::{self, Emit, FieldTable, Reach, command, not_made, usage};

pub const FIELDS: FieldTable = FieldTable::Model(forgejo_client::fields::FIELDS_USER_SETTINGS);

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Change your profile and preferences, touching only what you name.

An empty text clears a field:

  fjo user edit --full-name 'Ada Lovelace' --location London
  fjo user edit --website '' --hide-email

`fjo user avatar` sets the picture and `fjo user email` the addresses. Which address is the
primary one, the password and the visibility of the account are changed on the web.")]
pub struct Args {
    /// Display name
    #[arg(long, value_name = "TEXT")]
    pub full_name: Option<String>,
    /// What the profile says about you
    #[arg(short = 'd', long, value_name = "TEXT")]
    pub description: Option<String>,
    /// Website
    #[arg(long, value_name = "URL")]
    pub website: Option<String>,
    /// Location
    #[arg(long, value_name = "TEXT")]
    pub location: Option<String>,
    /// Pronouns
    #[arg(long, value_name = "TEXT")]
    pub pronouns: Option<String>,
    /// Language of the web pages, such as en-US or de-DE; empty for the browser's
    #[arg(long, value_name = "LANG", value_parser = language)]
    pub language: Option<String>,
    /// Theme of the web pages, such as forgejo-dark; empty for the instance's default
    #[arg(long, value_name = "NAME")]
    pub theme: Option<String>,
    /// How the web pages show a diff
    #[arg(long, value_name = "STYLE")]
    pub diff_view: Option<DiffView>,
    /// Keep your email address from other people
    #[arg(long, overrides_with = "no_hide_email")]
    pub hide_email: bool,
    /// Show your email address to signed-in people
    #[arg(long, overrides_with = "hide_email")]
    pub no_hide_email: bool,
    /// Show your pronouns to signed-in people only
    #[arg(long, overrides_with = "no_hide_pronouns")]
    pub hide_pronouns: bool,
    /// Show your pronouns to everybody
    #[arg(long, overrides_with = "hide_pronouns")]
    pub no_hide_pronouns: bool,
    /// Show your activity to nobody but you and the administrators
    #[arg(long, overrides_with = "no_hide_activity")]
    pub hide_activity: bool,
    /// Show your activity on your profile
    #[arg(long, overrides_with = "hide_activity")]
    pub no_hide_activity: bool,
    /// Suggest units that a repository of yours has switched off
    #[arg(long, overrides_with = "no_repo_unit_hints")]
    pub repo_unit_hints: bool,
    /// Do not suggest them
    #[arg(long, overrides_with = "repo_unit_hints")]
    pub no_repo_unit_hints: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DiffView {
    Unified,
    Split,
}

impl DiffView {
    fn as_str(self) -> &'static str {
        match self {
            Self::Unified => "unified",
            Self::Split => "split",
        }
    }
}

/// `en-US`, `fil`, or nothing. The column holds five characters, and a database that minds the
/// length (PostgreSQL) answers a longer one with a `500`.
fn language(s: &str) -> std::result::Result<String, Refusal> {
    let part = |p: &str| (2..=3).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphabetic());
    if s.is_empty() || (s.len() <= 5 && s.split('-').count() <= 2 && s.split('-').all(part)) {
        return Ok(s.to_owned());
    }
    Err(Refusal::new("a language is written like en-US, de-DE or fil"))
}

/// The body: what was named and nothing else. A usage error when nothing was.
fn body(args: &Args) -> Result<UserSettingsOptions> {
    let body = UserSettingsOptions {
        full_name: args.full_name.clone(),
        description: args.description.clone(),
        website: args.website.clone(),
        location: args.location.clone(),
        pronouns: args.pronouns.clone(),
        language: args.language.clone(),
        theme: args.theme.clone(),
        diff_view_style: args.diff_view.map(|view| view.as_str().to_owned()),
        hide_email: Switch::from_flags(args.hide_email, args.no_hide_email).get(),
        hide_pronouns: Switch::from_flags(args.hide_pronouns, args.no_hide_pronouns).get(),
        hide_activity: Switch::from_flags(args.hide_activity, args.no_hide_activity).get(),
        enable_repo_unit_hints: Switch::from_flags(args.repo_unit_hints, args.no_repo_unit_hints)
            .get(),
    };
    if body == UserSettingsOptions::default() {
        return Err(usage(
            "nothing to change; name a setting, such as --full-name, --description or --hide-email",
        ));
    }
    Ok(body)
}

pub async fn edit(api: &Api, emit: &mut Emit, args: &Args, reach: Reach<'_>) -> Result<()> {
    let asked = body(args)?;
    let mut now = api.user().update_user_settings(&asked).await?;
    let mut steps = Steps::default();
    steps.done("Forgejo accepted the edit of your account");
    let ended = if asked.theme.as_deref().is_some_and(|theme| !theme.is_empty()) {
        // The answer repeats the theme asked for, whether or not there is one.
        match api.user().get_user_settings().await {
            Ok(read) => {
                now = read;
                not_taken(&asked, &now, steps, reach)
            }
            Err(e) => Err(steps.failed("check that the instance has that theme", e, [])),
        }
    } else {
        not_taken(&asked, &now, steps, reach)
    };
    support::print_and_end(ended, || show(emit, &now))
}

fn show(emit: &mut Emit, now: &UserSettings) -> Result<()> {
    emit.detail(
        support::to_value(now)?,
        vec![
            ("name".to_owned(), now.full_name.clone()),
            ("description".to_owned(), now.description.clone()),
            ("website".to_owned(), now.website.clone()),
            ("location".to_owned(), now.location.clone()),
            ("pronouns".to_owned(), now.pronouns.clone()),
            ("language".to_owned(), now.language.clone()),
            ("theme".to_owned(), now.theme.clone()),
            ("diff view".to_owned(), now.diff_view_style.clone()),
            ("hide email".to_owned(), now.hide_email.to_string()),
            ("hide pronouns".to_owned(), now.hide_pronouns.to_string()),
            ("hide activity".to_owned(), now.hide_activity.to_string()),
            ("repo unit hints".to_owned(), now.enable_repo_unit_hints.to_string()),
        ],
    )
}

/// The error naming each setting of `asked` that `now` has otherwise.
fn not_taken(
    asked: &UserSettingsOptions,
    now: &UserSettings,
    steps: Steps,
    reach: Reach<'_>,
) -> Result<()> {
    let left_out = |why: String| not_made(why).look_with(command("api").operand("user/settings"));
    let mut failed: Vec<(String, Error)> = Vec::new();
    for (what, asked, now) in [
        ("full name", &asked.full_name, &now.full_name),
        ("description", &asked.description, &now.description),
        ("website", &asked.website, &now.website),
        ("location", &asked.location, &now.location),
        ("pronouns", &asked.pronouns, &now.pronouns),
        ("language", &asked.language, &now.language),
        ("diff view", &asked.diff_view_style, &now.diff_view_style),
    ] {
        if let Some(asked) = asked
            && asked != now
        {
            failed
                .push((format!("set the {what} to {asked:?}"), left_out(format!("it is {now:?}"))));
        }
    }
    if let Some(theme) = asked.theme.as_deref().filter(|t| !t.is_empty() && *t != now.theme) {
        let why = left_out(format!(
            "this instance has no such theme and shows its default, {}; the ones it has are under \
             your account's settings on the web, and `{}` keeps the default",
            now.theme,
            reach.command("user edit").flag_value("--theme", &now.theme)
        ));
        failed.push((format!("set the theme to {theme:?}"), why));
    }
    for (on, off, asked, now) in [
        ("hide the email address", "show the email address", asked.hide_email, now.hide_email),
        ("hide the pronouns", "show the pronouns", asked.hide_pronouns, now.hide_pronouns),
        ("hide the activity", "show the activity", asked.hide_activity, now.hide_activity),
        (
            "suggest repository units",
            "stop suggesting repository units",
            asked.enable_repo_unit_hints,
            now.enable_repo_unit_hints,
        ),
    ] {
        if let Some(asked) = asked.filter(|asked| *asked != now) {
            let doing = if asked { on } else { off };
            failed.push((doing.to_owned(), left_out("it is as it was".to_owned())));
        }
    }
    if failed.is_empty() {
        return Ok(());
    }
    match steps.several(failed, []) {
        Ok(e) => Err(e),
        // Not reached: a step is done.
        Err(failed) => failed.into_iter().next().map_or(Ok(()), |(_, e)| Err(e)),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;
    use serde_json::{Value, json};

    use super::*;
    use crate::cmd::support::testing as t;

    const AT: &str = "/api/v1/user/settings";

    fn now(over: Value) -> String {
        let mut now = json!({
            "full_name": "Ada", "description": "", "website": "", "location": "", "pronouns": "",
            "language": "en-US", "theme": "forgejo-auto", "diff_view_style": "unified",
            "hide_email": false, "hide_pronouns": false, "hide_activity": false,
            "enable_repo_unit_hints": true,
        });
        for (key, value) in over.as_object().unwrap() {
            now[key] = value.clone();
        }
        now.to_string()
    }

    /// The answer to the edit, and what is read after it.
    fn server(answer: Value, read: Value) -> Arc<FakeTransport> {
        let fake = t::on(t::transport(), "PATCH", AT, Canned::json(200, now(answer)));
        Arc::new(t::on(fake, "GET", AT, Canned::json(200, now(read))))
    }

    fn edit(flags: &[&str], fake: &Arc<FakeTransport>) -> (Result<()>, String) {
        t::run_captured(&[&["user", "edit"], flags].concat(), Arc::clone(fake), t::checkout)
    }

    /// Bug this prevents: a setting that was not named sent as empty, which clears it.
    #[test]
    fn only_what_is_named_is_sent_and_an_empty_text_clears() {
        for (flags, sent) in [
            (&["--website", ""][..], json!({"website": ""})),
            (&["--hide-email"], json!({"hide_email": true})),
            (&["--no-hide-email"], json!({"hide_email": false})),
            (&["--hide-email", "--no-hide-email"], json!({"hide_email": false})),
            (&["--no-repo-unit-hints"], json!({"enable_repo_unit_hints": false})),
            (&["--diff-view", "split"], json!({"diff_view_style": "split"})),
            (&["--theme", "", "--language", ""], json!({"theme": "", "language": ""})),
            (
                &["-d", "d", "--full-name", "F", "--location", "L", "--pronouns", "P"],
                json!({"description": "d", "full_name": "F", "location": "L", "pronouns": "P"}),
            ),
            (
                &["--hide-pronouns", "--no-hide-activity"],
                json!({"hide_pronouns": true, "hide_activity": false}),
            ),
        ] {
            let mut answer = sent.clone();
            if answer.get("theme").is_some() {
                answer["theme"] = json!("forgejo-auto");
            }
            let fake = server(answer, json!({}));
            edit(flags, &fake).0.unwrap_or_else(|e| panic!("{flags:?}: {e}"));
            assert_eq!(t::body(&fake, "PATCH", AT), sent, "{flags:?}");
            assert_eq!(t::requests(&fake).len(), 1, "{flags:?}");
        }
    }

    #[test]
    fn what_cannot_be_right_is_refused_before_any_request() {
        let fake = server(json!({}), json!({}));
        assert_eq!(edit(&[], &fake).0.unwrap_err().exit_code(), 2);
        assert_eq!(fake.call_count(), 0);
        for flags in [
            ["--language", "english"],
            ["--language", "en_US"],
            ["--language", "de-DEU"],
            ["--diff-view", "side"],
        ] {
            let argv = [&["fjo", "user", "edit"][..], &flags].concat();
            assert!(crate::cli::command().try_get_matches_from(argv).is_err(), "{flags:?}");
        }
    }

    /// Bug this prevents: a theme the instance does not have reported as set, since the answer to
    /// the edit repeats it.
    #[test]
    fn a_theme_is_read_back_and_an_unknown_one_is_an_error() {
        let known = server(json!({"theme": "forgejo-dark"}), json!({"theme": "forgejo-dark"}));
        let (result, out) = edit(&["--theme", "forgejo-dark", "--jq", ".theme"], &known);
        result.unwrap();
        assert_eq!(out, "forgejo-dark\n");

        let unknown = server(json!({"theme": "nope", "full_name": "F"}), json!({"full_name": "F"}));
        let (result, out) =
            edit(&["--theme", "nope", "--full-name", "F", "--jq", ".full_name"], &unknown);
        assert_eq!(out, "F\n", "what was taken is shown all the same");
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 1, "{e}");
        let said =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        assert!(said.contains("set the theme to \"nope\""), "{said}");
        assert!(said.contains("fjo user edit --host forge.test --theme forgejo-auto"), "{said}");
        assert!(said.contains("fjo api user/settings --host forge.test"), "{said}");
        assert!(!said.contains("full name"), "{said}");
    }

    /// Bug this prevents: an edit that was made, and nothing of it shown, because the read that
    /// checks the theme failed.
    #[test]
    fn an_edit_is_shown_when_the_theme_cannot_be_read_back() {
        let fake = t::on(
            t::transport(),
            "PATCH",
            AT,
            Canned::json(200, now(json!({"theme": "forgejo-dark", "location": "Rome"}))),
        );
        let fake = Arc::new(t::on(fake, "GET", AT, Canned::json(500, "{}")));
        let flags = ["--theme", "forgejo-dark", "--location", "Rome", "--jq", ".location"];
        let (result, out) = edit(&flags, &fake);
        assert_eq!(out, "Rome\n");
        let e = format!("{:?}", result.unwrap_err());
        assert!(e.contains("check that the instance has that theme"), "{e}");
    }

    /// Bug this prevents: a setting an older Forgejo does not know, passed over in its answer,
    /// reported as changed.
    #[test]
    fn each_setting_that_was_not_taken_is_named() {
        let fake = server(json!({"location": "Rome"}), json!({}));
        let flags =
            ["--full-name", "Ada", "--location", "London", "--hide-email", "--no-repo-unit-hints"];
        let e = edit(&flags, &fake).0.unwrap_err();
        assert_eq!(e.exit_code(), 1, "{e}");
        let said = format!("{e:?}");
        for named in
            ["set the location to", "hide the email address", "stop suggesting repository units"]
        {
            assert!(said.contains(named), "{named}: {said}");
        }
        assert!(!said.contains("set the full name"), "{said}");
    }

    #[test]
    fn the_settings_are_shown_as_they_are_now() {
        let fake = server(json!({"location": "London"}), json!({}));
        insta::assert_snapshot!(edit(&["--location", "London"], &fake).1);
    }
}
