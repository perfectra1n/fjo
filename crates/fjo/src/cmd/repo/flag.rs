//! `fjo repo flag`: the marks a site administrator puts on a repository.
//!
//! Forgejo has the routes only where `[repository] ENABLE_FLAGS` is set, which it is not by
//! default, and answers them for a site administrator alone. Without the setting they are an
//! ordinary 404, which on its own reads as a repository that is not there.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_core::error::{Error, ErrorKind, Resource, Result};
use forgejo_core::types::RepoSlug;
use forgejo_model::ReplaceFlagsOption;

use crate::args::{Refusal, YesArg};
use crate::cmd::support::steps::Steps;
use crate::cmd::support::{self, Emit, Window};
use crate::global::GlobalOpts;
use crate::output::{FieldKind, FieldSpec};
use crate::runtime::Runtime;

/// One `{"name": …}` object per flag; the API's bare strings have no field to select.
pub(crate) const FIELDS: &[FieldSpec] =
    &[FieldSpec { name: "name", kind: FieldKind::Str, doc: "the flag's name" }];

#[derive(Debug, Subcommand)]
#[command(long_about = "\
List and change the flags on a repository.

A flag is a name a site administrator marks a repository with; Forgejo and the
instance's own templates may read it. Every one of these commands needs a site
administrator's login, and an instance with [repository] ENABLE_FLAGS set.

  fjo repo flag list -R them/proj
  fjo repo flag add featured -R them/proj")]
pub enum Cmd {
    /// List the flags on a repository
    List,
    /// Add flags, leaving the others alone
    Add(NamesArgs),
    /// Remove flags, leaving the others alone
    Remove(NamesArgs),
    /// Replace every flag with exactly these
    Set(NamesArgs),
    /// Remove every flag
    Clear(ClearArgs),
}

#[derive(Debug, ClapArgs)]
pub struct NamesArgs {
    /// One or more flags
    #[arg(value_name = "FLAG", value_parser = name, required = true)]
    pub flags: Vec<String>,
}

#[derive(Debug, ClapArgs)]
pub struct ClearArgs {
    #[command(flatten)]
    pub yes: YesArg,
}

/// The value parser for a flag: the server would take a name with nothing in it, and no route
/// names that one afterwards.
fn name(typed: &str) -> std::result::Result<String, Refusal> {
    match typed.trim() {
        "" => Err(Refusal::new("a flag needs a name".to_owned())),
        name => Ok(name.to_owned()),
    }
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, cmd: &Cmd, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    let slug = &rt.repo(globals)?.slug;
    // Read first by the writes too: it says whether the instance has flags at all, and Forgejo
    // answers the removal of a flag that is not there as it does any other.
    let now = read(&api, slug).await?;
    let done = match cmd {
        Cmd::List => return show(emit, now, Window::whole(globals)),
        Cmd::Add(a) => {
            let (there, new): (Vec<_>, Vec<_>) =
                distinct(&a.flags).into_iter().partition(|flag| now.contains(flag));
            if !there.is_empty() {
                support::note(rt.term(), &format!("{slug} already has {}", there.join(", ")));
            }
            each(slug, &new, ("add", "added"), async |flag| {
                api.repo().add_flag(&slug.owner, &slug.name, flag).await
            })
            .await?
        }
        Cmd::Remove(a) => {
            let gone = distinct(&a.flags);
            if let Some(unknown) = gone.iter().find(|flag| !now.contains(flag)) {
                let has = match now.as_slice() {
                    [] => "It has none.".to_owned(),
                    flags => format!("It has: {}.", flags.join(", ")),
                };
                return Err(support::not_found(Resource::Other("flag"), unknown, slug)
                    .with_advice(format!("{has} Nothing was removed.")));
            }
            each(slug, &gone, ("remove", "removed"), async |flag| {
                api.repo().delete_flag(&slug.owner, &slug.name, flag).await
            })
            .await?
        }
        Cmd::Set(a) => {
            let flags = distinct(&a.flags);
            let done = format!("the flags of {slug} are now {}", flags.join(", "));
            let body = ReplaceFlagsOption { flags: Some(flags) };
            api.repo().replace_all_flags(&slug.owner, &slug.name, &body).await?;
            one(done)
        }
        Cmd::Clear(a) => {
            if !now.is_empty() {
                let what = format!("remove every flag from {slug} ({})", now.join(", "));
                support::confirm(a.yes, support::Action::Fragment(&what))?;
            }
            api.repo().delete_all_flags(&slug.owner, &slug.name).await?;
            one(format!("{slug} has no flags now"))
        }
    };
    let now = read(&api, slug).await.map_err(|e| {
        let retry = support::command("repo flag list").with_repo(slug);
        done.failed("read the flags back", e, [retry.into()])
    })?;
    show(emit, now, Window::ALL)
}

/// `names`, each once: Forgejo keeps a flag once, and fails on the second.
fn distinct(names: &[String]) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    for name in names {
        if !seen.contains(name) {
            seen.push(name.clone());
        }
    }
    seen
}

fn one(done: String) -> Steps {
    let mut steps = Steps::default();
    steps.done(done);
    steps
}

/// `act` on each of `flags`; the first that fails ends the command, with those before it said to
/// be done. `verb` is the subcommand, and what it does to a flag.
async fn each(
    slug: &RepoSlug,
    flags: &[String],
    (verb, done): (&str, &str),
    act: impl AsyncFn(&str) -> Result<()>,
) -> Result<Steps> {
    let mut steps = Steps::default();
    for (i, flag) in flags.iter().enumerate() {
        act(flag).await.map_err(|e| {
            let retry = support::command(&format!("repo flag {verb}")).with_repo(slug);
            let retry = flags[i..].iter().fold(retry, |cmd, flag| cmd.operand(flag));
            steps.failed(format!("{verb} flag {flag}"), e, [retry.into()])
        })?;
        steps.done(format!("flag {flag} was {done}"));
    }
    Ok(steps)
}

async fn read(api: &Api, slug: &RepoSlug) -> Result<Vec<String>> {
    let mut flags =
        api.repo().list_flags(&slug.owner, &slug.name).await.map_err(|e| explain(e, slug))?;
    flags.sort();
    Ok(flags)
}

/// Why the flags cannot be read, where Forgejo does not say.
fn explain(e: Error, slug: &RepoSlug) -> Error {
    if e.answered_not_found() || e.is_not_found() {
        return support::not_found(Resource::Other("list of flags for"), slug, slug).with_advice(
            "Flags are switched off on this instance. Its administrator switches them on with \
             ENABLE_FLAGS = true under [repository] in app.ini.",
        );
    }
    match e.kind() {
        ErrorKind::Forbidden { .. } => {
            e.with_hint("Only a site administrator may see or change the flags on a repository.")
        }
        _ => e,
    }
}

fn show(emit: &mut Emit, flags: Vec<String>, window: Window) -> Result<()> {
    super::templates::names(emit, window, flags, "flags")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex;

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const AT: &str = "/api/v1/repos/o/r/flags";

    /// A server whose o/r has `flags`, kept through the writes as Forgejo keeps them.
    fn server(flags: &[&str]) -> Arc<FakeTransport> {
        let kept = Arc::new(Mutex::new(flags.iter().map(|f| (*f).to_owned()).collect::<Vec<_>>()));
        let mut fake = t::transport();
        for flag in ["featured", "legacy", "new"] {
            let at = format!("{AT}/{flag}");
            let (adds, drops) = (kept.clone(), kept.clone());
            fake = t::on_fn(fake, "PUT", &at, move |_| {
                adds.lock().unwrap().push(flag.to_owned());
                t::empty()
            });
            fake = t::on_fn(fake, "DELETE", &at, move |_| {
                drops.lock().unwrap().retain(|f| f != flag);
                t::empty()
            });
        }
        let (all, set) = (kept.clone(), kept.clone());
        fake = t::on_fn(fake, "PUT", AT, move |call| {
            let body: serde_json::Value = serde_json::from_str(&call.body_str()).unwrap();
            *set.lock().unwrap() = serde_json::from_value(body["flags"].clone()).unwrap();
            t::empty()
        });
        fake = t::on_fn(fake, "DELETE", AT, move |_| {
            all.lock().unwrap().clear();
            t::empty()
        });
        Arc::new(t::on_fn(fake, "GET", AT, move |_| {
            Canned::json(200, serde_json::to_string(&*kept.lock().unwrap()).unwrap())
        }))
    }

    fn writes(fake: &FakeTransport) -> Vec<String> {
        t::requests(fake).into_iter().filter(|r| !r.starts_with("GET")).collect()
    }

    #[test]
    fn every_verb_prints_the_flags_as_they_are_afterwards() {
        insta::assert_snapshot!(t::output_report(
            &[
                &["repo", "flag", "list"],
                &["repo", "flag", "list", "--json", "name"],
                &["repo", "flag", "add", "new", "featured", "new"],
                &["repo", "flag", "remove", "legacy", "new"],
                &["repo", "flag", "set", "new", "legacy", "new"],
                &["repo", "flag", "clear"],
                &["repo", "flag", "clear", "--yes"],
                &["repo", "flag", "list", "--json", "name"],
                &["repo", "flag", "remove", "new"],
            ],
            &server(&["legacy", "featured"]),
            t::checkout,
        ));
    }

    /// Bug this prevents: a flag that is there sent again, and a mistyped one "removed".
    #[test]
    fn only_what_changes_is_sent_and_an_unknown_flag_stops_the_removal() {
        let fake = server(&["featured"]);
        t::run_argv(&["repo", "flag", "add", "featured", "new"], fake.clone(), t::checkout)
            .unwrap();
        assert_eq!(writes(&fake), [format!("PUT {AT}/new")]);

        let fake = server(&["featured"]);
        let argv = ["repo", "flag", "remove", "featured", "legcy"];
        let err = t::run_argv(&argv, fake.clone(), t::checkout).unwrap_err();
        assert_eq!(err.exit_code(), 5, "{err}");
        assert!(err.to_string().contains("no flag legcy"), "{err}");
        assert!(writes(&fake).is_empty(), "{:?}", writes(&fake));
    }

    /// Bug this prevents: flags that are switched off read as a repository that is not there.
    #[test]
    fn an_instance_without_flags_and_an_account_without_the_right_say_so() {
        for (status, says) in [(404, "ENABLE_FLAGS"), (403, "site administrator")] {
            let refusal = Canned::json(status, r#"{"message":"no"}"#);
            let fake = Arc::new(t::on(t::transport(), "GET", AT, refusal));
            for argv in [&["repo", "flag", "list"][..], &["repo", "flag", "add", "x"]] {
                let err = t::run_argv(argv, fake.clone(), t::checkout).unwrap_err();
                let shown = forgejo_core::error::render::render(&err, Default::default());
                assert!(shown.contains(says), "{shown}");
            }
            assert!(writes(&fake).is_empty());
        }
    }
}
