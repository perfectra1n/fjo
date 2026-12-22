//! `fjo variable` — Actions variables at repository, organization and user scope.
//!
//! The sibling of [`crate::cmd::secret`], and deliberately sharing its `--org`/`--user` scope
//! flags (`secret::ScopeArgs`) so the two cannot drift: `--user` naming a different owner in
//! `secret set` than in `variable set` would be the kind of difference nobody notices until a
//! value lands somewhere it should not.
//!
//! Two things differ from secrets, both because a variable is *not* a secret:
//!
//! * **`get` works.** `GET …/actions/variables/{name}` returns the value, so there is a `get`
//!   here and a refusal in `secret`.
//! * **`set` is an upsert built from two routes.** Forgejo splits create (`POST`) from update
//!   (`PUT`) and answers 400/404 respectively when you pick the wrong one, while `gh variable
//!   set` is idempotent. So `set` reads the variable first and then chooses. That costs one extra
//!   GET and removes an error nobody can act on.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::{Api, query};
use forgejo_core::error::Result;
use forgejo_model::{ActionVariable, CreateVariableOption, UpdateVariableOption};

use crate::args::YesArg;
use crate::cmd::secret::{self, Scope, ScopeArgs};
use crate::cmd::support;
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{Emit, FieldTable, Prepared, Shown};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List variables and their values
    List(ListArgs),
    /// Print one variable's value
    Get(GetArgs),
    /// Create or update a variable
    Set(SetArgs),
    /// Delete a variable
    Delete(DeleteArgs),
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
pub struct GetArgs {
    /// The variable's name
    #[arg(value_name = "NAME")]
    pub name: String,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
#[command(group(clap::ArgGroup::new("what").required(true).args(["name", "env_file"])))]
pub struct SetArgs {
    /// The variable's name
    #[arg(value_name = "NAME")]
    pub name: Option<String>,
    /// The value. Omit it to read one from stdin
    #[arg(value_name = "VALUE")]
    pub value: Option<String>,
    #[command(flatten)]
    pub scope: ScopeArgs,
    /// Read the value from a file; `-` means stdin
    #[arg(short = 'F', long = "body-file", value_name = "FILE", conflicts_with = "value")]
    pub body_file: Option<support::FileArg>,
    /// Set every NAME=value of a dotenv file; `-` means stdin
    #[arg(short = 'f', long = "env-file", value_name = "FILE",
          conflicts_with_all = ["value", "body_file"])]
    pub env_file: Option<support::FileArg>,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    /// The variable's name
    #[arg(value_name = "NAME")]
    pub name: String,
    #[command(flatten)]
    pub scope: ScopeArgs,
    #[command(flatten)]
    pub yes: YesArg,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, fields_for(&args.command))? else {
        return Ok(());
    };
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        match &args.command {
            Cmd::List(a) => list(rt, emit, globals, &api, a).await,
            Cmd::Get(a) => get(rt, emit, globals, &api, a).await,
            Cmd::Set(a) => set(rt, globals, &api, a).await,
            Cmd::Delete(a) => delete(rt, globals, &api, a).await,
        }
    })
}

fn fields_for(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::List(_) => FieldTable::Op("getRepoVariablesList"),
        Cmd::Get(_) => FieldTable::Op("getRepoVariable"),
        Cmd::Set(_) | Cmd::Delete(_) => FieldTable::REPORTS,
    }
}

async fn list(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &ListArgs,
) -> Result<()> {
    let scope = args.scope.resolve(rt, globals)?;
    let window = support::Window::new(globals);
    let vars: Vec<ActionVariable> = match &scope {
        Scope::Repo(slug) => {
            let q = query::GetRepoVariablesListQuery::default();
            window.drain(api.repo().get_repo_variables_list(&slug.owner, &slug.name, &q)).await?
        }
        Scope::Org(org) => {
            let q = query::GetOrgVariablesListQuery::default();
            window.drain(api.org().get_org_variables_list(org, &q)).await?
        }
        Scope::User => {
            let q = query::GetUserVariablesListQuery::default();
            window.drain(api.user().get_user_variables_list(&q)).await?
        }
    };

    let shown = Shown::truncated("variables").window(window);
    emit.list_value(support::to_value(&vars)?, vars.len(), shown, |t| {
        t.headers(["NAME", "VALUE"]);
        for v in &vars {
            t.row([v.name.clone(), v.data.clone()]);
        }
    })
}

async fn get(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &GetArgs,
) -> Result<()> {
    let scope = args.scope.resolve(rt, globals)?;
    let var = fetch(api, &scope, &args.name).await?;
    // Two columns rather than the bare value, because `--jq .data` (or `--json data`) is the
    // scriptable form and a human wants to see which name they asked for.
    emit.detail(
        support::to_value(&var)?,
        vec![("name".to_owned(), var.name.clone()), ("value".to_owned(), var.data.clone())],
    )
}

async fn set(rt: &Runtime, globals: &GlobalOpts, api: &Api, args: &SetArgs) -> Result<()> {
    let put = async |scope: &Scope, name: &str, value: String| {
        let did = upsert(api, scope, name, value).await?;
        support::note(rt.term(), &format!("{did} {name} for {scope}"));
        Ok(())
    };
    match (&args.name, &args.env_file) {
        (Some(name), _) => {
            check_name(name).map_err(support::usage)?;
            let scope = args.scope.resolve(rt, globals)?;
            put(&scope, name, read_value(name, args)?).await
        }
        (None, Some(file)) => {
            let pairs = secret::read_env_file(file, check_name)?;
            let scope = args.scope.resolve(rt, globals)?;
            let again = scope.again("variable set", globals, file);
            let put = async |name: &str, value: &str| put(&scope, name, value.to_owned()).await;
            secret::set_each(&pairs, again, put).await
        }
        (None, None) => Err(support::usage("pass the variable's NAME, or --env-file")),
    }
}

/// A name Forgejo accepts for a variable: one it accepts for a secret, but `CI`, which every job
/// has set already (`services/actions/variables.go`).
fn check_name(name: &str) -> std::result::Result<(), String> {
    if name.eq_ignore_ascii_case("CI") {
        return Err(format!("{name}: Forgejo keeps this name, which every job has set already"));
    }
    secret::check_name(name)
}

/// Create the variable or change its value, and say which. Forgejo has a route for each and none
/// for both: `POST` answers "variable already exists", and `PUT` of a missing one 404, and neither
/// tells the user anything they can act on. So it is asked first.
///
/// Only the server saying that it is not there makes one: a read that failed for another reason (a
/// 5xx, a refused token) says nothing about it.
async fn upsert(api: &Api, scope: &Scope, name: &str, value: String) -> Result<&'static str> {
    match fetch(api, scope, name).await {
        Ok(_) => {
            let body = UpdateVariableOption { name: Some(name.to_owned()), value };
            match scope {
                Scope::Repo(s) => {
                    api.repo().update_repo_variable(&s.owner, &s.name, name, &body).await
                }
                Scope::Org(org) => api.org().update_org_variable(org, name, &body).await,
                Scope::User => api.user().update_user_variable(name, &body).await,
            }?;
            Ok("updated")
        }
        Err(e) if e.answered_not_found() => {
            let body = CreateVariableOption { value };
            match scope {
                Scope::Repo(s) => {
                    api.repo().create_repo_variable(&s.owner, &s.name, name, &body).await
                }
                Scope::Org(org) => api.org().create_org_variable(org, name, &body).await,
                Scope::User => api.user().create_user_variable(name, &body).await,
            }?;
            Ok("created")
        }
        Err(e) => Err(e),
    }
}

async fn delete(rt: &Runtime, globals: &GlobalOpts, api: &Api, args: &DeleteArgs) -> Result<()> {
    let scope = args.scope.resolve(rt, globals)?;
    // A name is acted on as typed: the delete is what finds a missing one.
    let plan = Plan::resolve(
        &[args.name.as_str()],
        async |name: &&str| Ok(*name),
        |name| name.to_ascii_uppercase(),
    )
    .await?;
    plan.confirm(args.yes, |name| format!("delete the variable {name} from {scope}"))?;
    plan.run(async |name| {
        match &scope {
            Scope::Repo(slug) => {
                api.repo().delete_repo_variable(&slug.owner, &slug.name, name).await?
            }
            Scope::Org(org) => api.org().delete_org_variable(org, name).await?,
            Scope::User => api.user().delete_user_variable(name).await?,
        }
        support::note(rt.term(), &format!("deleted {name} from {scope}"));
        Ok(())
    })
    .await
}

async fn fetch(api: &Api, scope: &Scope, name: &str) -> Result<ActionVariable> {
    match scope {
        Scope::Repo(slug) => api.repo().get_repo_variable(&slug.owner, &slug.name, name).await,
        Scope::Org(org) => api.org().get_org_variable(org, name).await,
        Scope::User => api.user().get_user_variable(name).await,
    }
}

/// The value: the positional argument, a file, or stdin.
///
/// Unlike a secret this is not sensitive, so there is no hidden prompt — and unlike a secret it
/// takes a positional `VALUE`, matching `gh variable set NAME VALUE`.
fn read_value(name: &str, args: &SetArgs) -> Result<String> {
    if let Some(v) = &args.value {
        return Ok(v.clone());
    }
    // One trailing newline removed, by the same rule as a piped secret: `echo x | …` is the
    // common shape, and the newline would otherwise become part of the value.
    let shape = support::Shape::TrimNewline;
    match &args.body_file {
        Some(file) => support::value_file::read_value("--body-file", file, shape),
        // An absent value reads stdin only when something is piped in, so a terminal is told
        // what to pass instead of waiting.
        None => support::value_file::read_piped(
            &format!(
                "no value for {name}: pass it as an argument, with --body-file FILE, or on stdin"
            ),
            shape,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use forgejo_core::http::transport::Canned;
    use forgejo_core::http::{Auth, Client, FakeTransport, RetryPolicy};
    use forgejo_core::types::RepoSlug;
    use std::sync::Arc;

    fn api_for(fake: Arc<FakeTransport>) -> Api {
        Api::new(
            Client::builder("https://git.example.org", Auth::token("t"))
                .transport(fake)
                .retry(RetryPolicy { max: 1, ..RetryPolicy::default() })
                .probe_404(false)
                .build()
                .expect("a well-formed base URL"),
        )
    }

    fn set_args(value: Option<&str>) -> SetArgs {
        SetArgs {
            name: Some("REGISTRY".to_owned()),
            value: value.map(str::to_owned),
            scope: ScopeArgs { org: None, user: false },
            body_file: None,
            env_file: None,
        }
    }

    /// Bug this prevents: `variable set` on an existing variable failing with "variable already
    /// exists" because it always POSTs. `gh variable set` is an upsert and scripts assume it.
    #[tokio::test]
    async fn set_updates_when_the_variable_exists_and_creates_when_it_does_not() {
        let existing = Arc::new(
            FakeTransport::new()
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/repos/o/r/actions/variables/REGISTRY",
                    Canned::json(200, r#"{"name":"REGISTRY","data":"old"}"#),
                )
                .on(
                    "PUT".parse().unwrap(),
                    "/api/v1/repos/o/r/actions/variables/REGISTRY",
                    Canned::new(204),
                ),
        );
        let api = api_for(existing.clone());
        let scope = Scope::Repo(RepoSlug::new("o", "r"));
        assert_eq!(upsert(&api, &scope, "REGISTRY", "new".into()).await.unwrap(), "updated");
        assert_eq!(existing.calls().last().unwrap().method, "PUT");

        let missing = Arc::new(
            FakeTransport::new()
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/repos/o/r/actions/variables/REGISTRY",
                    Canned::json(404, r#"{"message":"variable not found"}"#),
                )
                .on(
                    "POST".parse().unwrap(),
                    "/api/v1/repos/o/r/actions/variables/REGISTRY",
                    Canned::new(201),
                ),
        );
        let api = api_for(missing.clone());
        assert_eq!(upsert(&api, &scope, "REGISTRY", "new".into()).await.unwrap(), "created");
        assert_eq!(missing.calls().last().unwrap().method, "POST");

        // A read that failed says nothing about the variable: nothing is created.
        for status in [401, 403, 502] {
            let fake = FakeTransport::new().fallback(Canned::json(status, r#"{"message":"no"}"#));
            let failing = Arc::new(fake);
            let api = api_for(failing.clone());
            upsert(&api, &scope, "REGISTRY", "new".into()).await.unwrap_err();
            assert!(failing.calls().iter().all(|c| c.method == "GET"), "{status}");
        }
    }

    /// Each scope has its own three routes, and `--user` is the one with no GitHub equivalent.
    #[tokio::test]
    async fn every_scope_reads_from_its_own_route() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/repos/o/r/actions/variables/V",
                    Canned::json(200, r#"{"name":"V","data":"repo"}"#),
                )
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/orgs/acme/actions/variables/V",
                    Canned::json(200, r#"{"name":"V","data":"org"}"#),
                )
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/user/actions/variables/V",
                    Canned::json(200, r#"{"name":"V","data":"user"}"#),
                ),
        );
        let api = api_for(fake);
        for (scope, expected) in [
            (Scope::Repo(RepoSlug::new("o", "r")), "repo"),
            (Scope::Org("acme".to_owned()), "org"),
            (Scope::User, "user"),
        ] {
            assert_eq!(fetch(&api, &scope, "V").await.unwrap().data, expected);
        }
    }

    #[test]
    fn a_value_comes_from_the_argument_or_a_file() {
        assert_eq!(read_value("REGISTRY", &set_args(Some("ghcr.io"))).unwrap(), "ghcr.io");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v.txt");
        std::fs::write(&path, "ghcr.io\n").unwrap();
        let mut args = set_args(None);
        args.body_file = Some(support::FileArg::Path(path));
        // The trailing newline `echo` (or an editor) added is not part of the value.
        assert_eq!(read_value("REGISTRY", &args).unwrap(), "ghcr.io");
    }

    /// Snapshot of both output modes. The VALUE column exists here and cannot exist for secrets,
    /// which is the whole distinction between the two groups.
    #[test]
    fn variable_list_output_goldens() {
        use crate::output::Term;
        let vars = vec![
            ActionVariable {
                name: "REGISTRY".into(),
                data: "ghcr.io".into(),
                ..Default::default()
            },
            ActionVariable {
                name: "DEPLOY_ENV".into(),
                data: "staging".into(),
                ..Default::default()
            },
        ];
        let mut report = String::new();
        for (label, term, globals) in [
            ("human/tty", Term::tty(80), GlobalOpts::default()),
            ("human/piped", Term::piped(), GlobalOpts::default()),
            (
                "json/piped",
                Term::piped(),
                GlobalOpts { json: Some("name,data".into()), ..Default::default() },
            ),
        ] {
            let out = crate::cmd::support::testing::emitted(
                &globals,
                FieldTable::Op("getRepoVariablesList"),
                &term,
                |e| {
                    e.list_value(
                        serde_json::to_value(&vars).unwrap(),
                        vars.len(),
                        Shown::truncated("variables"),
                        |t| {
                            t.headers(["NAME", "VALUE"]);
                            for v in &vars {
                                t.row([v.name.clone(), v.data.clone()]);
                            }
                        },
                    )
                },
            );
            report.push_str(&format!("== {label}\n{}", out));
        }
        insta::assert_snapshot!(report);
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const VARS: &str =
        r#"[{"name":"REGISTRY","data":"ghcr.io"},{"name":"DEPLOY_ENV","data":"staging"}]"#;
    const VAR: &str = r#"{"name":"REGISTRY","data":"ghcr.io"}"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, the empty list, and the leaves
    /// that print no document.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/actions/variables", t::one_page(VARS));
        let fake = t::on(fake, "GET", "/api/v1/orgs/acme/actions/variables", t::one_page("[]"));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/actions/variables/REGISTRY",
            Canned::json(200, VAR),
        );
        let fake = t::on(fake, "PUT", "/api/v1/repos/o/r/actions/variables/REGISTRY", t::empty());
        let fake =
            t::on(fake, "DELETE", "/api/v1/repos/o/r/actions/variables/REGISTRY", t::empty());

        let runs: [&[&str]; 14] = [
            &["variable", "list"],
            &["variable", "list", "--json", "name,data"],
            &["variable", "list", "--jq", ".[].name"],
            &["variable", "list", "--json"],
            &["variable", "list", "--org", "acme"],
            &["variable", "list", "--org", "acme", "--json", "name"],
            &["variable", "get", "REGISTRY"],
            &["variable", "get", "REGISTRY", "--json", "data"],
            &["variable", "get", "REGISTRY", "--jq", ".data"],
            &["variable", "set", "REGISTRY", "quay.io"],
            &["variable", "set", "REGISTRY", "quay.io", "--json"],
            &["variable", "set", "REGISTRY", "quay.io", "--jq", "."],
            &["variable", "delete", "REGISTRY", "--yes"],
            &["variable", "delete", "REGISTRY", "--yes", "--json", "name"],
        ];
        insta::assert_snapshot!(t::output_report(&runs, &Arc::new(fake), t::checkout));
    }
}
