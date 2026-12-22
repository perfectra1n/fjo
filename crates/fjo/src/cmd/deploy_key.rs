//! `fjo deploy-key` — a repository's deploy keys.
//!
//! `gh` has `gh repo deploy-key`; `tea` has nothing at all, which is an open request upstream.
//! The command name is `deploy-key` (hyphen) while the module is `deploy_key`, because Rust
//! module names cannot carry a hyphen and the *command* name is the one users type.
//!
//! # Read-only is the default, and write access is spelled out
//!
//! `CreateKeyOption.read_only` defaults to `false`, i.e. the API's own default hands out **push
//! access**. That is the wrong default for a credential you paste into a CI job, and it is the
//! kind of wrong default nobody notices until the key is used to force-push. So:
//!
//! * `fjo deploy-key add id_ed25519.pub` adds a read-only key.
//! * `--read-only` is accepted and is a no-op, for scripts that want to say it out loud.
//! * `--allow-write` is the only way to get a writable key, and `list` prints the access level
//!   as its own column so an audit is one command.
//!
//! # The title comes from the key
//!
//! An OpenSSH public key's third field is its comment — usually `user@host` — and that is a far
//! better default title than making everyone invent one. `-t/--title` overrides it; a key with no
//! comment is an error that names the flag rather than a key called `""`.

use std::path::PathBuf;

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::forgejo_model::{CreateKeyOption, DeployKey};
use forgejo_core::error::Result;
use forgejo_core::types::ids::KeyId;

use crate::args::YesArg;
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, Emit, FieldTable, Prepared};
use crate::global::GlobalOpts;
use crate::output::Table;

const OP_LIST: &str = "repoListKeys";
const OP_ONE: &str = "repoGetKey";

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List the repository's deploy keys and what each one may do
    List,
    /// Add a deploy key, read-only unless --allow-write is given
    Add(AddArgs),
    /// Show one deploy key
    View(ViewArgs),
    /// Remove a deploy key
    Delete(DeleteArgs),
}

#[derive(Debug, ClapArgs)]
pub struct AddArgs {
    /// A file holding one OpenSSH public key; `-` reads stdin
    #[arg(value_name = "KEY-FILE")]
    pub key_file: PathBuf,

    /// Name for the key. Defaults to the key's own comment.
    ///
    /// Spelled long-only: `docs/porcelain-conventions.md` reserves `-t` for `--title`, but the
    /// global `--template` already owns `-t` and clap answers a duplicate short with a panic.
    #[arg(long, value_name = "TITLE")]
    pub title: Option<String>,

    /// Add the key with read-only access. This is already the default; say it for clarity.
    #[arg(long, conflicts_with = "allow_write")]
    pub read_only: bool,

    /// Allow pushes with this key (disabled by default)
    #[arg(long)]
    pub allow_write: bool,
}

#[derive(Debug, ClapArgs)]
pub struct ViewArgs {
    /// The key's numeric id, as shown by `fjo deploy-key list`
    #[arg(value_parser = crate::args::refusing::<KeyId>, value_name = "ID")]
    pub id: KeyId,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    #[arg(value_parser = crate::args::refusing::<KeyId>, value_name = "ID")]
    pub id: KeyId,
    #[command(flatten)]
    pub yes: YesArg,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let table = match &args.command {
        Cmd::List => FieldTable::Op(OP_LIST),
        Cmd::Add(_) | Cmd::View(_) => FieldTable::Op(OP_ONE),
        Cmd::Delete(_) => FieldTable::REPORTS,
    };
    let Prepared::Ready(emit) = Emit::prepare(globals, table)? else { return Ok(()) };

    // The key is read before the runtime exists: a missing file should be reported as a missing
    // file, not preceded by a complaint about configuration. Reading stdin here also keeps it out
    // of the async block, where a blocking read would stall the reactor.
    let ready = Ready::read(&args.command, &mut std::io::stdin())?;

    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        let slug = rt.repo(globals)?.slug.clone();

        match ready {
            Ready::List => {
                let q = forgejo_client::query::RepoListKeysQuery::default();
                let ops = api.repo();
                let keys = support::fetch(
                    globals,
                    support::Window::new(globals),
                    ops.list_keys(&slug.owner, &slug.name, &q),
                    |p| ops.list_keys_page(&slug.owner, &slug.name, &q, p),
                )
                .await?;
                let shown = keys.counted("deploy keys");
                let keys = keys.items;
                emit.list(&keys, shown, |table| {
                    table.headers(["ID", "TITLE", "ACCESS", "FINGERPRINT"]);
                    for k in &keys {
                        table.row([
                            k.id.to_string(),
                            k.title.clone(),
                            access(k).to_owned(),
                            k.fingerprint.clone(),
                        ]);
                    }
                })
            }

            Ready::Add(pending) => {
                let key = api.repo().create_key(&slug.owner, &slug.name, &pending.option).await?;
                emit.done(&format!("added {} deploy key {} ({})", access(&key), key.id, key.title));
                emit.one(&key, |t| detail(t, &key))
            }

            Ready::View(a) => {
                let key = api.repo().get_key(&slug.owner, &slug.name, a.id.get()).await?;
                emit.one(&key, |t| detail(t, &key))
            }

            Ready::Delete(a) => {
                // An id is acted on as typed: the delete is what finds a missing one.
                let plan = Plan::resolve(&[a.id], async |id: &KeyId| Ok(*id), |id| *id).await?;
                plan.confirm(a.yes, |id| format!("delete deploy key {id} from {slug}"))?;
                plan.run(async |id| {
                    api.repo().delete_key(&slug.owner, &slug.name, id.get()).await?;
                    emit.done(&format!("deleted deploy key {id}"));
                    Ok(())
                })
                .await
            }
        }
    })
}

/// A subcommand with what it reads locally already read, so an `add` whose key file is missing
/// fails before the runtime starts.
enum Ready<'a> {
    List,
    Add(Pending),
    View(&'a ViewArgs),
    Delete(&'a DeleteArgs),
}

impl<'a> Ready<'a> {
    fn read(command: &'a Cmd, stdin: &mut dyn std::io::Read) -> Result<Self> {
        Ok(match command {
            Cmd::List => Self::List,
            Cmd::Add(a) => Self::Add(Pending::read(a, stdin)?),
            Cmd::View(a) => Self::View(a),
            Cmd::Delete(a) => Self::Delete(a),
        })
    }
}

/// A validated `add`, assembled before any network or runtime work happens.
#[derive(Debug)]
struct Pending {
    option: CreateKeyOption,
}

impl Pending {
    fn read(args: &AddArgs, stdin: &mut dyn std::io::Read) -> Result<Self> {
        let raw = support::editor::read_source(&args.key_file, stdin)?;
        let key = raw.trim();
        if key.is_empty() {
            return Err(support::usage(format!(
                "{} held no key; a deploy key is one line of OpenSSH public key",
                args.key_file.display()
            )));
        }
        if key.lines().count() > 1 {
            return Err(support::usage(format!(
                "{} holds {} lines; Forgejo takes one key per deploy key, so add them one at a \
                 time",
                args.key_file.display(),
                key.lines().count()
            )));
        }
        let title = match &args.title {
            Some(t) => t.clone(),
            None => comment_of(key).ok_or_else(|| {
                support::usage("this key has no comment to use as a title; name it with --title")
            })?,
        };
        Ok(Self {
            option: CreateKeyOption {
                key: key.to_owned(),
                // The inversion is the point: the flag a user has to *add* is the dangerous one.
                read_only: Some(!args.allow_write),
                title,
            },
        })
    }
}

/// The comment field of an OpenSSH public key: `ssh-ed25519 AAAA… deploy@ci`.
fn comment_of(key: &str) -> Option<String> {
    let mut parts = key.split_whitespace();
    let _algorithm = parts.next()?;
    let _blob = parts.next()?;
    // The comment may itself contain spaces, so take the whole remainder rather than one field.
    let rest: Vec<&str> = parts.collect();
    (!rest.is_empty()).then(|| rest.join(" "))
}

fn access(k: &DeployKey) -> &'static str {
    if k.read_only { "read-only" } else { "read-write" }
}

fn detail(table: &mut Table, k: &DeployKey) {
    table.row(["id".to_owned(), k.id.to_string()]);
    table.row(["title".to_owned(), k.title.clone()]);
    table.row(["access".to_owned(), access(k).to_owned()]);
    table.row(["fingerprint".to_owned(), k.fingerprint.clone()]);
    table.row(["key".to_owned(), k.key.clone()]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing;
    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;
    use std::sync::Arc;

    const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAI deploy@ci";

    fn add(title: Option<&str>, allow_write: bool) -> AddArgs {
        AddArgs {
            key_file: PathBuf::from("-"),
            title: title.map(str::to_owned),
            read_only: false,
            allow_write,
        }
    }

    /// The bug this exists to prevent: honouring `CreateKeyOption`'s own `read_only: false`
    /// default, which quietly hands a CI job push access to the repository.
    #[test]
    fn add_is_read_only_unless_write_is_asked_for() {
        let mut stdin = KEY.as_bytes();
        let p = Pending::read(&add(None, false), &mut stdin).unwrap();
        assert_eq!(p.option.read_only, Some(true), "a deploy key must default to read-only");

        let mut stdin = KEY.as_bytes();
        let p = Pending::read(&add(None, true), &mut stdin).unwrap();
        assert_eq!(
            p.option.read_only,
            Some(false),
            "--allow-write is the only way to a writable key"
        );
    }

    /// Bug this prevents: uploading a key titled `""`, which is unidentifiable in the web UI and
    /// impossible to revoke with confidence.
    #[test]
    fn the_title_defaults_to_the_keys_comment() {
        let mut stdin = KEY.as_bytes();
        assert_eq!(Pending::read(&add(None, false), &mut stdin).unwrap().option.title, "deploy@ci");

        let mut stdin = KEY.as_bytes();
        assert_eq!(
            Pending::read(&add(Some("forge runner"), false), &mut stdin).unwrap().option.title,
            "forge runner"
        );

        // A comment with spaces survives whole rather than being cut at the first one.
        let mut stdin = "ssh-rsa AAAA my laptop key".as_bytes();
        assert_eq!(
            Pending::read(&add(None, false), &mut stdin).unwrap().option.title,
            "my laptop key"
        );

        // No comment: name the flag instead of inventing a title.
        let mut stdin = "ssh-ed25519 AAAAC3Nz".as_bytes();
        let e = Pending::read(&add(None, false), &mut stdin).unwrap_err();
        assert!(e.to_string().contains("--title"), "{e}");
    }

    /// Bug this prevents: pasting an `authorized_keys` file and uploading only the first line, or
    /// uploading a many-line blob the server rejects with a message about base64.
    #[test]
    fn several_keys_in_one_file_are_refused_by_name() {
        let mut stdin = format!("{KEY}\n{KEY}\n").into_bytes();
        let mut cursor: &[u8] = &mut stdin;
        let e = Pending::read(&add(None, false), &mut cursor).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("one key"), "{e}");
    }

    #[tokio::test]
    async fn add_posts_the_key_to_the_repository_collection() {
        let fake = Arc::new(testing::on(
            FakeTransport::new(),
            "POST",
            "/api/v1/repos/acme/widget/keys",
            Canned::json(201, r#"{"id":3,"title":"deploy@ci","read_only":true}"#),
        ));
        let api = testing::api(fake.clone());
        let mut stdin = KEY.as_bytes();
        let pending = Pending::read(&add(None, false), &mut stdin).unwrap();
        let key = api.repo().create_key("acme", "widget", &pending.option).await.unwrap();
        assert_eq!(key.id.to_string(), "3");

        let body: serde_json::Value = serde_json::from_str(&fake.calls()[0].body_str()).unwrap();
        assert_eq!(body["read_only"], serde_json::json!(true));
        assert_eq!(body["title"], serde_json::json!("deploy@ci"));
        assert_eq!(body["key"], serde_json::json!(KEY));
    }

    /// The access column is the reason `list` is worth a porcelain command at all: `read_only`
    /// as a bare `true`/`false` in JSON is one glance harder to audit than a word.
    #[test]
    fn the_list_view_spells_out_the_access_level() {
        let keys: Vec<DeployKey> = serde_json::from_str(
            r#"[{"id":1,"title":"ci","read_only":true,"fingerprint":"SHA256:aa"},
                {"id":2,"title":"release","read_only":false,"fingerprint":"SHA256:bb"}]"#,
        )
        .unwrap();
        let out = testing::emitted(
            &GlobalOpts::default(),
            crate::cmd::support::FieldTable::REPORTS,
            &crate::output::Term::piped(),
            |emit| {
                emit.list(
                    &keys,
                    crate::cmd::support::Shown::counted("deploy keys").total(Some(2)),
                    |table| {
                        table.headers(["ID", "TITLE", "ACCESS", "FINGERPRINT"]);
                        for k in &keys {
                            table.row([
                                k.id.to_string(),
                                k.title.clone(),
                                access(k).to_owned(),
                                k.fingerprint.clone(),
                            ]);
                        }
                    },
                )
            },
        );
        insta::assert_snapshot!(out);
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const KEYS: &str = r#"[{"id":3,"title":"ci","key":"ssh-ed25519 AAAA ci","fingerprint":"SHA256:abc","read_only":true}]"#;
    const KEY: &str = r#"{"id":3,"title":"ci","key":"ssh-ed25519 AAAA ci","fingerprint":"SHA256:abc","read_only":true}"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let file = dir.path().join("ci.pub");
        std::fs::write(&file, "ssh-ed25519 AAAA ci\n").expect("a key file");
        let file = file.display().to_string();

        let fake = t::on(t::transport(), "GET", "/api/v1/repos/o/r/keys", t::one_page(KEYS));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/empty/keys", t::one_page("[]"));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/keys/3", Canned::json(200, KEY));
        let fake = t::on(fake, "POST", "/api/v1/repos/o/r/keys", Canned::json(201, KEY));
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/keys/3", t::empty());

        let runs: [&[&str]; 13] = [
            &["deploy-key", "list"],
            &["deploy-key", "list", "--json", "id,title"],
            &["deploy-key", "list", "--jq", ".[].fingerprint"],
            &["deploy-key", "list", "--json"],
            &["deploy-key", "list", "-R", "o/empty"],
            &["deploy-key", "list", "-R", "o/empty", "--json", "id"],
            &["deploy-key", "view", "3"],
            &["deploy-key", "view", "3", "--json", "title"],
            &["deploy-key", "add", &file],
            &["deploy-key", "add", &file, "--jq", ".id"],
            &["deploy-key", "delete", "3", "--yes"],
            &["deploy-key", "delete", "3", "--yes", "--json", "id"],
            &["deploy-key", "delete", "3", "--json"],
        ];
        let fake = Arc::new(fake);
        let report = t::output_report(&runs, &fake, t::checkout);
        insta::assert_snapshot!(report.replace(&file, "ci.pub"));

        // `--output` gets what stdout would have, and stdout gets nothing.
        let (printed, saved) =
            t::printed_and_saved(&["deploy-key", "view", "3"], &fake, t::checkout);
        assert_eq!(printed, saved);
        assert!(!saved.is_empty());
    }
}
