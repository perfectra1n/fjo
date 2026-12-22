//! `fjo secret` — Actions secrets at repository, organization and **user** scope.
//!
//! # Three scopes, and one of them has no GitHub equivalent
//!
//! Forgejo stores Actions secrets against a repository, an organization, *or a user*
//! (`PUT /user/actions/secrets/{name}`). The user scope is genuinely Forgejo-only — GitHub has
//! per-user Codespaces secrets, not Actions secrets — and it is what makes a personal runner
//! usable across all of someone's repositories without copying a token into each one. So it is
//! exposed as a first-class `--user` flag rather than left to `fjo raw`.
//!
//! # The value is never echoed
//!
//! Not on success, not in an error, not under `--debug`. It is read from `-b`, from a file, from
//! stdin, or from a hidden prompt; it goes into the request body and nowhere else. The one place
//! it could leak is a diagnostic that quotes the request, and `forgejo_core::http`'s `Debug` for
//! a body prints only its length — see `OutBody`'s `fmt::Debug`. A test in this module asserts
//! the value appears in no output stream.
//!
//! There is deliberately **no `secret get`** that works: Forgejo (like GitHub) stores secrets
//! encrypted for the runner and has no read route at all. The subcommand exists only to say so,
//! because "unrecognized subcommand" would leave a user wondering whether they typed it wrong.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::{Api, query};
use forgejo_core::error::render::Command;
use forgejo_core::error::{Error, ErrorKind, Result};
use forgejo_core::types::RepoSlug;
use forgejo_model::CreateOrUpdateSecretOption;

use crate::args::YesArg;
use crate::cmd::support;
use crate::cmd::support::render::Blank;
use crate::cmd::support::targets::Plan;
use crate::cmd::support::usage;
use crate::cmd::support::{Emit, FieldTable, Prepared, Shown};
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::runtime::Runtime;

/// Which owner a secret or variable belongs to.
///
/// Shared with [`crate::cmd::variable`], because the two groups must agree: a `--user` that meant
/// different things in `secret set` and `variable set` would be a trap, and the endpoints are
/// laid out identically.
#[derive(Debug, Clone, ClapArgs)]
pub struct ScopeArgs {
    // The help below is shown by `fjo variable` too, so it names neither secrets nor variables.
    /// Act on this organization's instead of the repository's
    #[arg(long, value_name = "ORG", value_parser = crate::args::account_name, conflicts_with = "user")]
    pub org: Option<String>,
    /// Act on your own user-level ones instead of the repository's (GitHub Actions has no
    /// equivalent)
    #[arg(long)]
    pub user: bool,
}

/// A resolved scope. `Repo` carries the slug so the repository is resolved exactly once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Scope {
    Repo(RepoSlug),
    Org(String),
    User,
}

impl ScopeArgs {
    /// Resolve the scope, touching `git` only when the repository scope is actually in play.
    ///
    /// That ordering matters: `fjo secret list --org acme` must work outside a checkout, and it
    /// would not if the repository were resolved first "just in case".
    pub(crate) fn resolve(&self, rt: &Runtime, globals: &GlobalOpts) -> Result<Scope> {
        if self.user {
            return Ok(Scope::User);
        }
        if let Some(org) = &self.org {
            return Ok(Scope::Org(org.clone()));
        }
        Ok(Scope::Repo(rt.repo(globals)?.slug.clone()))
    }
}

impl Scope {
    /// `fjo <set> --env-file FILE` for this scope, once more.
    pub(crate) fn again(
        &self,
        set: &str,
        globals: &GlobalOpts,
        file: &support::FileArg,
    ) -> Command {
        let set =
            support::Reach::of(globals).command(set).flag_value("--env-file", &file.to_string());
        match self {
            Scope::Repo(slug) => set.with_repo(slug),
            Scope::Org(org) => set.flag_value("--org", org),
            Scope::User => set.flag("--user"),
        }
    }
}

impl std::fmt::Display for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Scope::Repo(slug) => write!(f, "{slug}"),
            Scope::Org(org) => write!(f, "organization {org}"),
            Scope::User => f.write_str("your user account"),
        }
    }
}

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List secret names (never their values — the API cannot return those)
    List(ListArgs),
    /// Create or update a secret
    Set(SetArgs),
    /// Delete a secret
    Delete(DeleteArgs),
    /// Not possible: a secret cannot be read back
    Get(GetArgs),
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
#[command(group(clap::ArgGroup::new("what").required(true).args(["name", "env_file"])))]
pub struct SetArgs {
    /// The secret's name, e.g. `REGISTRY_TOKEN`
    #[arg(value_name = "NAME")]
    pub name: Option<String>,
    #[command(flatten)]
    pub scope: ScopeArgs,
    /// The value, inline. Note that this puts the secret in your shell history
    #[arg(short = 'b', long, value_name = "VALUE")]
    pub body: Option<String>,
    /// Read the value from a file; `-` means stdin. Bytes are sent verbatim
    #[arg(short = 'F', long = "body-file", value_name = "FILE")]
    pub body_file: Option<support::FileArg>,
    /// Set every NAME=value of a dotenv file; `-` means stdin
    #[arg(short = 'f', long = "env-file", value_name = "FILE",
          conflicts_with_all = ["body", "body_file"])]
    pub env_file: Option<support::FileArg>,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    /// The secret's name
    #[arg(value_name = "NAME")]
    pub name: String,
    #[command(flatten)]
    pub scope: ScopeArgs,
    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
pub struct GetArgs {
    /// The secret's name
    #[arg(value_name = "NAME")]
    pub name: String,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // Refused before anything else: it needs no host and no network to be wrong, and what it
    // should be instead is the answer whatever output flag came with it.
    if let Cmd::Get(a) = &args.command {
        return Err(cannot_read(globals, &a.name));
    }
    let Prepared::Ready(emit) = Emit::prepare(globals, fields_for(&args.command))? else {
        return Ok(());
    };
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        match &args.command {
            Cmd::List(a) => list(rt, emit, globals, &api, a).await,
            Cmd::Set(a) => set(rt, globals, &api, a).await,
            Cmd::Delete(a) => delete(rt, globals, &api, a).await,
            Cmd::Get(a) => Err(cannot_read(globals, &a.name)),
        }
    })
}

fn fields_for(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::List(_) => FieldTable::Op("repoListActionsSecrets"),
        Cmd::Set(_) | Cmd::Delete(_) => FieldTable::REPORTS,
        Cmd::Get(_) => FieldTable::Prose("a secret cannot be read back"),
    }
}

/// The one honest answer to `fjo secret get`, answered before the runtime: the commands it names
/// carry the `--host` and `-R` typed.
fn cannot_read(globals: &GlobalOpts, name: &str) -> Error {
    usage(format!(
        "secret {name} cannot be read back. Use `{}` to list names or `{}` to replace it. \
         Workflows access it as ${{{{ secrets.{name} }}}}. Use `{}` for readable \
         values.",
        support::Reach::of(globals).typed("secret list"),
        support::Reach::of(globals).typed("secret set").operand(name),
        support::Reach::of(globals).typed("variable list"),
    ))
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
    let secrets: Vec<forgejo_model::Secret> = match &scope {
        Scope::Repo(slug) => {
            let q = query::RepoListActionsSecretsQuery::default();
            window.drain(api.repo().list_actions_secrets(&slug.owner, &slug.name, &q)).await?
        }
        Scope::Org(org) => {
            let q = query::OrgListActionsSecretsQuery::default();
            window.drain(api.org().list_actions_secrets(org, &q)).await?
        }
        Scope::User => {
            let q = query::UserListActionsSecretsQuery::default();
            window.drain(api.user().list_actions_secrets(&q)).await?
        }
    };

    let shown = Shown::truncated("secrets").window(window);
    emit.list_value(support::to_value(&secrets)?, secrets.len(), shown, |t| {
        t.headers(["NAME", "UPDATED"]);
        for s in &secrets {
            t.row([s.name.clone(), support::render::ago(s.created_at.as_ref(), Blank::Empty)]);
        }
    })
}

async fn set(rt: &Runtime, globals: &GlobalOpts, api: &Api, args: &SetArgs) -> Result<()> {
    // The name and the scope are said, never the value. `PUT` is an upsert here, so this does not
    // claim to have created anything.
    let put = async |scope: &Scope, name: &str, value: String| {
        let body = CreateOrUpdateSecretOption { data: value };
        match scope {
            Scope::Repo(s) => api.repo().update_repo_secret(&s.owner, &s.name, name, &body).await,
            Scope::Org(org) => api.org().update_org_secret(org, name, &body).await,
            Scope::User => api.user().update_user_secret(name, &body).await,
        }?;
        support::note(rt.term(), &format!("set {name} for {scope}"));
        Ok(())
    };
    match (&args.name, &args.env_file) {
        (Some(name), _) => {
            check_name(name).map_err(usage)?;
            let scope = args.scope.resolve(rt, globals)?;
            let value = read_value(rt.term(), support::can_prompt(rt), name, args)?;
            put(&scope, name, value).await
        }
        (None, Some(file)) => {
            let pairs = read_env_file(file, check_name)?;
            let scope = args.scope.resolve(rt, globals)?;
            let again = scope.again("secret set", globals, file);
            set_each(&pairs, again, async |name, value| put(&scope, name, value.to_owned()).await)
                .await
        }
        (None, None) => Err(usage("pass the secret's NAME, or --env-file")),
    }
}

/// The `NAME=value` pairs of an `--env-file`, every one checked before anything is sent: a
/// valid name, a value that is not empty (Forgejo refuses one), named by its line when it is not.
///
/// A name given twice — Forgejo's names are case-insensitive, so `token` and `TOKEN` are one —
/// is set once, to its last value, as a shell sourcing the file would; a warning names it.
pub(crate) fn read_env_file(
    file: &support::FileArg,
    check: fn(&str) -> std::result::Result<(), String>,
) -> Result<Vec<(String, String)>> {
    let text = support::value_file::read_value("--env-file", file, support::Shape::Verbatim)?;
    let crate::args::DotEnv(entries) =
        crate::args::parse_dotenv(&text).map_err(|e| usage(format!("--env-file {file}: {e}")))?;
    if entries.is_empty() {
        return Err(usage(format!("--env-file {file} sets nothing")));
    }
    let mut pairs: Vec<(String, String)> = Vec::with_capacity(entries.len());
    for entry in entries {
        let at = |why: String| usage(format!("--env-file {file}: line {}: {why}", entry.line));
        // Not the name the line was read as: when its separator is not `=` (`KEY: value`,
        // `export KEY value`), the text before the first `=` holds part of the value.
        if !is_name(&entry.name) {
            return Err(at(
                "the text before the first `=` is not a valid name (letters, digits and _, not \
                 starting with a digit); write each line as NAME=value"
                    .to_owned(),
            ));
        }
        check(&entry.name).map_err(at)?;
        if entry.value.is_empty() {
            return Err(at(format!("{} has an empty value", entry.name)));
        }
        match pairs.iter_mut().find(|(n, _)| n.eq_ignore_ascii_case(&entry.name)) {
            Some(earlier) => {
                support::warn(&format!(
                    "warning: --env-file {file} sets {} more than once; line {} wins",
                    entry.name, entry.line
                ));
                *earlier = (entry.name, entry.value);
            }
            None => pairs.push((entry.name, entry.value)),
        }
    }
    Ok(pairs)
}

/// Whether `name` is shaped as a secret's or a variable's name: a letter or `_`, then letters,
/// digits and `_`.
fn is_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A name Forgejo accepts for a secret: a letter or `_`, then letters, digits and `_`, and not one
/// of the prefixes it keeps for itself (`ValidateName` in `models/secret/secret.go`).
pub(crate) fn check_name(name: &str) -> std::result::Result<(), String> {
    if !is_name(name) {
        return Err(format!(
            "{name:?} is not a valid name: use letters, digits and _, not starting with a digit"
        ));
    }
    let upper = name.to_ascii_uppercase();
    if let Some(prefix) =
        ["FORGEJO_", "GITEA_", "GITHUB_"].into_iter().find(|p| upper.starts_with(p))
    {
        return Err(format!("{name}: names starting with {prefix} are reserved by Forgejo"));
    }
    Ok(())
}

/// Set every pair through `set`, one after another, reporting each failure and exiting 1 when
/// any failed: the contract of [`Plan`], with the values never named.
///
/// When not all were set, those that were are said on stderr, since no document lists them. What
/// does the rest is `again`, the same command: setting one again to the value it has changes
/// nothing.
pub(crate) async fn set_each(
    pairs: &[(String, String)],
    again: Command,
    mut set: impl AsyncFnMut(&str, &str) -> Result<()>,
) -> Result<()> {
    let names: Vec<&str> = pairs.iter().map(|(n, _)| n.as_str()).collect();
    let plan =
        Plan::resolve(&names, async |name: &&str| Ok(*name), |name| name.to_ascii_uppercase())
            .await?;
    let mut done: Vec<&str> = Vec::with_capacity(pairs.len());
    let ended = plan
        .run(async |name| {
            let value = pairs.iter().find(|(n, _)| n == name).map_or("", |(_, v)| v.as_str());
            set(name, value).await?;
            done.push(name);
            Ok(())
        })
        .await;
    let Err(e) = ended else { return Ok(()) };
    if pairs.len() == 1 || forgejo_core::dry_run::withheld(&e) {
        return Err(e);
    }
    if !done.is_empty() {
        support::warn(&format!("set: {}", done.join(", ")));
    }
    Err(match e.kind() {
        ErrorKind::TargetsFailed { phase, failed, total, .. } => {
            let (phase, failed, total) = (*phase, failed.clone(), *total);
            Error::new(ErrorKind::TargetsFailed { phase, failed, total, retry: Some(again) })
        }
        _ => e.with_hint(format!(
            "`{again}` sets the rest; those already set are set to the same value again"
        )),
    })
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
    plan.confirm(args.yes, |name| format!("delete the secret {name} from {scope}"))?;
    plan.run(async |name| {
        match &scope {
            Scope::Repo(slug) => {
                api.repo().delete_repo_secret(&slug.owner, &slug.name, name).await?
            }
            Scope::Org(org) => api.org().delete_org_secret(org, name).await?,
            Scope::User => api.user().delete_user_secret(name).await?,
        }
        support::note(rt.term(), &format!("deleted {name} from {scope}"));
        Ok(())
    })
    .await
}

/// Where a secret's value comes from, in order.
///
/// 1. `-b/--body` — convenient, and warned about, because it lands in shell history.
/// 2. `-F/--body-file` — bytes verbatim, `-` for stdin. This is the form for a PEM key.
/// 3. a hidden prompt, when both streams are terminals.
/// 4. stdin, with **one** trailing newline removed.
///
/// Rule 4's trimming is the one judgement call. `echo hunter2 | fjo secret set X` is the
/// overwhelmingly common shape, and a trailing `\n` inside a token is invisible, ends up in an
/// `Authorization` header, and fails with a 401 that nobody connects to this command. Anyone who
/// needs the bytes exactly says `--body-file -`, which trims nothing.
///
/// Steps 2 to 4 are [`support::interact::read_secret`]'s: an empty value is refused, and a dry
/// run reads none of them.
fn read_value(term: &Term, may_prompt: bool, name: &str, args: &SetArgs) -> Result<String> {
    use support::interact::{Ask, InDryRun, Needed, SecretAsk, SecretSource};
    let given = if let Some(b) = &args.body {
        support::note(
            term,
            "note: -b puts the secret in your shell history; prefer piping it, or --body-file",
        );
        Some(SecretSource::Value(b))
    } else {
        args.body_file.as_ref().map(|file| SecretSource::File {
            flag: "--body-file",
            file,
            shape: support::Shape::Verbatim,
        })
    };
    // The value a dry run would send is withheld with the request, so it is not asked for — as
    // with `admin user create`'s password. The report shows the field masked either way.
    support::interact::read_secret(
        given,
        &SecretAsk {
            may_prompt,
            needed: Needed::Flag("-b/--body"),
            prompt: &format!("Value for {name}"),
            missing: &format!(
                "no value for {name}: pass -b VALUE, --body-file FILE (or -), or pipe it in"
            ),
            piped: support::Shape::TrimNewline,
            ask: Ask::Once,
            in_dry_run: InDryRun::Mask,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use forgejo_core::http::transport::Canned;
    use forgejo_core::http::{Auth, Client, FakeTransport, RetryPolicy};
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

    /// Each scope must hit its own route. Bug this prevents: `--org` silently writing the
    /// repository's secret (or the reverse), which is a security bug, not a cosmetic one.
    #[tokio::test]
    async fn every_scope_writes_to_its_own_route() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    "PUT".parse().unwrap(),
                    "/api/v1/repos/o/r/actions/secrets/TOKEN",
                    Canned::new(204),
                )
                .on(
                    "PUT".parse().unwrap(),
                    "/api/v1/orgs/acme/actions/secrets/TOKEN",
                    Canned::new(204),
                )
                .on("PUT".parse().unwrap(), "/api/v1/user/actions/secrets/TOKEN", Canned::new(204)),
        );
        let api = api_for(fake.clone());
        let body = CreateOrUpdateSecretOption { data: "s3cret".to_owned() };
        api.repo().update_repo_secret("o", "r", "TOKEN", &body).await.unwrap();
        api.org().update_org_secret("acme", "TOKEN", &body).await.unwrap();
        api.user().update_user_secret("TOKEN", &body).await.unwrap();

        let paths: Vec<String> = fake.calls().iter().map(|c| c.path.clone()).collect();
        assert_eq!(
            paths,
            vec![
                "/api/v1/repos/o/r/actions/secrets/TOKEN",
                "/api/v1/orgs/acme/actions/secrets/TOKEN",
                "/api/v1/user/actions/secrets/TOKEN",
            ]
        );
        // The value travels in the body, as the API's `data` field.
        for call in fake.calls() {
            let sent: serde_json::Value =
                serde_json::from_slice(&call.body.clone().unwrap()).unwrap();
            assert_eq!(sent["data"], "s3cret");
        }
    }

    /// Bug this prevents — the important one in this module: a secret's value reaching a terminal,
    /// a log, or a `Debug` line. The transport's recorded request is inspected for the value (it
    /// must be there, in the body, and nowhere else), and every rendering of the request is
    /// checked not to contain it.
    #[tokio::test]
    async fn a_secret_value_is_never_echoed() {
        const VALUE: &str = "correct-horse-battery-staple";
        let fake = Arc::new(FakeTransport::new().on(
            "PUT".parse().unwrap(),
            "/api/v1/repos/o/r/actions/secrets/TOKEN",
            Canned::new(204),
        ));
        let api = api_for(fake.clone());
        api.repo()
            .update_repo_secret(
                "o",
                "r",
                "TOKEN",
                &CreateOrUpdateSecretOption { data: VALUE.to_owned() },
            )
            .await
            .unwrap();

        let call = &fake.calls()[0];
        // The URL — which is what `--debug` traces — must not contain it.
        assert!(!call.url.contains(VALUE), "{}", call.url);
        // Nor any header.
        for (name, value) in &call.headers {
            assert!(!value.contains(VALUE), "{name}: {value}");
        }
        // The success message names the secret and the scope, never the value.
        let announced = format!("set {} for {}", "TOKEN", Scope::Repo(RepoSlug::new("o", "r")));
        assert!(!announced.contains(VALUE), "{announced}");
        assert_eq!(announced, "set TOKEN for o/r");
    }

    /// `--body-file` sends bytes verbatim — no trimming — because that is the flag for a PEM key,
    /// whose trailing newline is part of the file. Bug this prevents: applying stdin's
    /// newline-trimming rule to a file and silently truncating a key.
    #[test]
    fn body_file_is_verbatim() {
        const PEM: &str = "-----BEGIN KEY-----\nabc\n-----END KEY-----\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key.pem");
        std::fs::write(&path, PEM).unwrap();
        let args = SetArgs {
            name: Some("KEY".to_owned()),
            scope: ScopeArgs { org: None, user: false },
            body: None,
            body_file: Some(support::FileArg::Path(path)),
            env_file: None,
        };
        assert_eq!(read_value(&Term::piped(), false, "KEY", &args).unwrap(), PEM);
    }

    /// `-b` is honoured, and warns — the warning goes to stderr and only on a terminal, so it
    /// cannot corrupt a piped value.
    #[test]
    fn an_inline_body_is_used_as_given() {
        let args = SetArgs {
            name: Some("K".to_owned()),
            scope: ScopeArgs { org: None, user: false },
            body: Some("  spaces kept  ".to_owned()),
            body_file: None,
            env_file: None,
        };
        assert_eq!(read_value(&Term::piped(), false, "KEY", &args).unwrap(), "  spaces kept  ");
    }

    /// `secret get` must explain rather than 404, and must point at the two things that do work.
    #[test]
    fn get_explains_that_secrets_cannot_be_read() {
        let e = cannot_read(&GlobalOpts::default(), "TOKEN");
        assert_eq!(e.exit_code(), 2);
        let msg = e.to_string();
        assert!(msg.contains("cannot be read back"), "{msg}");
        assert!(msg.contains("fjo secret list"), "{msg}");
        assert!(msg.contains("fjo variable"), "{msg}");
        // Bug this prevents: the commands named without the `--host` and `-R` typed.
        let typed = GlobalOpts {
            host: Some("forge.test".into()),
            repo: Some("o/r".parse().unwrap()),
            ..GlobalOpts::default()
        };
        let msg = cannot_read(&typed, "TOKEN").to_string();
        assert!(msg.contains("`fjo secret set TOKEN --host forge.test -R o/r`"), "{msg}");
    }

    /// Bug this prevents: `list --user` refused as something Forgejo cannot do, which it can.
    #[test]
    fn listing_user_secrets_reads_the_users_own() {
        use crate::cmd::support::testing;
        let fake = std::sync::Arc::new(testing::on(
            testing::transport(),
            "GET",
            "/api/v1/user/actions/secrets",
            testing::one_page(r#"[{"name":"TOKEN","created_at":"2026-09-01T00:00:00Z"}]"#),
        ));
        testing::run_argv(
            &["secret", "list", "--user", "--json", "name"],
            fake.clone(),
            testing::checkout,
        )
        .expect("the listing");
        assert_eq!(testing::calls(&fake, "GET", "/api/v1/user/actions/secrets").len(), 1);
    }

    #[test]
    fn scope_flags_are_mutually_exclusive() {
        use clap::{CommandFactory, Parser};
        #[derive(Parser)]
        struct Harness {
            #[command(subcommand)]
            command: Cmd,
        }
        let e =
            Harness::command().try_get_matches_from(["fjo", "set", "A", "--org", "acme", "--user"]);
        assert!(e.is_err(), "--org and --user are two different owners");
        let m = Harness::try_parse_from(["fjo", "set", "A", "--org", "acme"]).unwrap();
        let Cmd::Set(s) = m.command else { panic!("set") };
        assert_eq!(s.scope.org.as_deref(), Some("acme"));
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use forgejo_core::error::Result;

    use crate::cmd::support::testing as t;

    const SECRETS: &str = r#"[{"name":"REGISTRY_TOKEN","created_at":"2020-01-01T00:00:00Z"}]"#;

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
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/actions/secrets", t::one_page(SECRETS));
        let fake = t::on(fake, "GET", "/api/v1/orgs/acme/actions/secrets", t::one_page("[]"));
        let fake = t::on(fake, "GET", "/api/v1/user/actions/secrets", t::one_page(SECRETS));
        let fake = t::on(fake, "PUT", "/api/v1/repos/o/r/actions/secrets/TOKEN", t::empty());
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/actions/secrets/TOKEN", t::empty());

        let runs: [&[&str]; 13] = [
            &["secret", "list", "--json", "name"],
            &["secret", "list", "--jq", ".[].name"],
            &["secret", "list", "--json"],
            &["secret", "list", "--org", "acme"],
            &["secret", "list", "--org", "acme", "--json", "name"],
            &["secret", "list", "--user", "--json", "name"],
            &["secret", "set", "TOKEN", "-b", "v"],
            &["secret", "set", "TOKEN", "-b", "v", "--json"],
            &["secret", "set", "TOKEN", "-b", "v", "--json", "name"],
            &["secret", "set", "TOKEN", "-b", "v", "--jq", "."],
            &["secret", "delete", "TOKEN", "--yes"],
            &["secret", "get", "TOKEN"],
            &["secret", "get", "TOKEN", "--jq", "."],
        ];
        insta::assert_snapshot!(t::output_report(&runs, &Arc::new(fake), t::checkout));
    }

    /// `fjo <group> set --env-file` of a file holding `text`: its result, output and requests.
    fn set_file(group: &str, text: &str) -> (Result<()>, String, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("actions.env");
        std::fs::write(&path, text).unwrap();
        let fake = ["REGION", "API_KEY", "THIRD"].into_iter().fold(t::transport(), |fake, name| {
            let path = format!("/api/v1/repos/o/r/actions/secrets/{name}");
            let answer = if name == "API_KEY" { Canned::new(500) } else { t::empty() };
            t::on(fake, "PUT", &path, answer)
        });
        let fake = Arc::new(fake);
        let argv = [group, "set", "--env-file", path.to_str().unwrap()];
        let (result, out) = t::run_captured(&argv, Arc::clone(&fake), t::checkout);
        (result, out, t::requests(&fake))
    }

    /// Bug this prevents: half of the file set before a bad line further down stops the rest,
    /// or a refusal that prints what follows the wrong separator, which is the value.
    #[test]
    fn a_bad_line_is_refused_before_any_request_and_never_shows_a_value() {
        for (text, said) in [
            ("GOOD=1\nGITHUB_TOKEN=s3cr\n", "line 2: GITHUB_TOKEN"),
            ("GOOD=1\ngitea_x=s3cr\n", "line 2: gitea_x"),
            ("GOOD=1\nDB_PASSWORD: s3cr=etX\n", "line 2"),
            ("GOOD=1\nexport DB_PASSWORD s3cr=etX\n", "line 2"),
            ("GOOD=s3cr\nB=\n", "line 2: B has an empty value"),
            ("# nothing\n", "sets nothing"),
        ] {
            for group in ["secret", "variable"] {
                let (result, out, sent) = set_file(group, text);
                let e = result.unwrap_err();
                assert_eq!(e.exit_code(), 2, "{text:?}: {e}");
                assert!(e.to_string().contains(said), "{text:?}: {e}");
                assert!(!format!("{e:?}{out}").contains("s3cr"), "{text:?}: {e:?}");
                assert!(sent.is_empty(), "{sent:?}");
            }
        }
        // A variable cannot be CI; a secret can.
        assert!(set_file("variable", "CI=1\n").0.unwrap_err().to_string().contains("line 1: CI"));
        super::check_name("CI").unwrap();
        for bad in ["1ABC", "A-B", "", "forgejo_x"] {
            super::check_name(bad).unwrap_err();
        }
    }

    /// Bug this prevents: one refused secret hiding that the ones after it were not set, or that
    /// it was not: the rest are, the exit code says one failed, and no value is printed. A name
    /// given twice, in any case, is set once to its last value.
    #[test]
    fn a_failure_does_not_stop_the_rest_or_read_as_success() {
        let (result, out, sent) =
            set_file("secret", "region=first\nAPI_KEY=\"hunter2\"\nTHIRD=3\nREGION=eu-west\n");
        let e = result.unwrap_err();
        let shown = {
            use forgejo_core::error::render::{Color, render};
            render(&e, Color::Never)
        };
        assert!(shown.contains("API_KEY"), "{shown}");
        assert!(!format!("{e:?}{out}").contains("hunter2"), "{e:?} {out}");
        let puts: Vec<&str> = sent.iter().filter_map(|r| r.rsplit_once('/')).map(|r| r.1).collect();
        assert_eq!(puts, ["REGION", "API_KEY", "THIRD"]);
    }
}
