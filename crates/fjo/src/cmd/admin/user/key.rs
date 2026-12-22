//! `fjo admin user key` — the SSH keys of another account.
//!
//! `fjo user ssh-key` manages your own keys; these routes (`/admin/users/{u}/keys`) let a site
//! administrator add a key to somebody else's account, or take one away. The listing is the
//! account's public `/users/{u}/keys`, so it shows exactly what `delete` can act on.
//!
//! `delete` checks that the id is one of *that* account's keys before deleting: Forgejo's route
//! takes the account and the id, and an id copied from the wrong listing must be refused rather
//! than answered with a 404 that reads like the account is missing.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::{Api, query};
use forgejo_core::error::{Error, ErrorKind, Resource, Result};
use forgejo_core::types::ids::KeyId;
use forgejo_model::PublicKey;
use futures::TryStreamExt;

use crate::args::{UserArg, YesArg};
use crate::cmd::support::{self, Emit, FieldTable, FileArg, Shape, Shown};
use crate::cmd::user::{ssh_key_body, ssh_key_table};
use crate::global::GlobalOpts;

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List an account's SSH keys
    List(ListArgs),
    /// Add an SSH key to an account, from a file, or from stdin with `-`
    Add(AddArgs),
    /// Delete one of an account's SSH keys by id
    Delete(DeleteArgs),
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// The account's login, or `@me`
    #[arg(value_name = "USERNAME")]
    pub username: UserArg,
}

#[derive(Debug, ClapArgs)]
pub struct AddArgs {
    /// The account's login, or `@me`
    #[arg(value_name = "USERNAME")]
    pub username: UserArg,
    /// A file containing one public key; `-` reads stdin
    #[arg(value_name = "FILE")]
    pub file: FileArg,
    /// A label for the key; defaults to the key's own comment
    #[arg(long, value_name = "TEXT")]
    pub title: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    /// The account's login, or `@me`
    #[arg(value_name = "USERNAME")]
    pub username: UserArg,
    /// The key's id, as `fjo admin user key list` prints it
    #[arg(value_name = "ID", value_parser = crate::args::refusing::<KeyId>)]
    pub id: KeyId,
    #[command(flatten)]
    pub yes: YesArg,
}

pub fn fields(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::List(_) | Cmd::Add(_) => FieldTable::Model(forgejo_client::fields::FIELDS_PUBLIC_KEY),
        Cmd::Delete(_) => FieldTable::REPORTS,
    }
}

pub fn writes(cmd: &Cmd) -> bool {
    match cmd {
        Cmd::List(_) => false,
        Cmd::Add(_) | Cmd::Delete(_) => true,
    }
}

pub async fn run(api: &Api, globals: &GlobalOpts, emit: &mut Emit, cmd: &Cmd) -> Result<()> {
    match cmd {
        Cmd::List(a) => list(api, globals, emit, a).await,
        Cmd::Add(a) => add(api, emit, a).await,
        Cmd::Delete(a) => delete(api, emit, a, support::Reach::of(globals)).await,
    }
}

async fn list(api: &Api, globals: &GlobalOpts, emit: &mut Emit, args: &ListArgs) -> Result<()> {
    let q = query::UserListKeysQuery::default();
    let username = args.username.resolve(api).await?;
    let window = support::Window::new(globals);
    let keys: Vec<PublicKey> = window.drain(api.user().list_keys(&username, &q)).await?;
    emit.list_value(
        support::to_value(&keys)?,
        keys.len(),
        Shown::truncated("SSH keys").window(window),
        |t| {
            ssh_key_table(t, &keys);
        },
    )
}

async fn add(api: &Api, emit: &mut Emit, args: &AddArgs) -> Result<()> {
    let material = support::value_file::read_value("<FILE>", &args.file, Shape::Verbatim)?;
    let body = ssh_key_body(&material, args.title.as_deref())?;
    let username = args.username.resolve(api).await?;
    let created = api.admin().create_public_key(&username, &body).await?;
    emit.done(&format!("added SSH key {} ({}) to {username}", created.id, created.title,));
    emit.detail(
        support::to_value(&created)?,
        vec![
            ("id".to_owned(), created.id.to_string()),
            ("title".to_owned(), created.title.clone()),
            ("fingerprint".to_owned(), created.fingerprint.clone()),
        ],
    )
}

/// `reach` is how the listing a refusal names reaches this instance.
async fn delete(
    api: &Api,
    emit: &mut Emit,
    args: &DeleteArgs,
    reach: support::Reach<'_>,
) -> Result<()> {
    let q = query::UserListKeysQuery::default();
    let username = args.username.resolve(api).await?;
    let missing = NotListed { username: &username, id: args.id, reach };
    let keys: Vec<PublicKey> = api.user().list_keys(&username, &q).try_collect().await?;
    // Refused before anything is sent when the id is not in the listing: Forgejo skips its owner
    // check when the account is a site administrator, so an id copied from another listing would
    // delete someone else's key.
    let Some(key) = keys.iter().find(|k| k.id == args.id) else {
        return Err(missing.error());
    };
    let shown = describe(key, &username);
    support::confirm(args.yes, support::Action::Fragment(&format!("delete {shown}")))?;
    api.admin().delete_user_public_key(&username, args.id.get()).await.map_err(|e| {
        if forgejo_core::dry_run::withheld(&e) || !refused_as_not_theirs(&e) {
            e
        } else {
            missing.not_theirs(e)
        }
    })?;
    emit.done(&format!("deleted {shown}"));
    Ok(())
}

/// Forgejo's answer to an id that is not the account's key: a 404 (no such key) or the 403 that
/// says the key is another account's. Any other 403 (not a site administrator, say) is not.
fn refused_as_not_theirs(e: &Error) -> bool {
    match e.kind() {
        ErrorKind::Forbidden { server_message } => {
            server_message.contains("do not have access to this key")
        }
        _ => e.is_not_found(),
    }
}

/// "SSH key laptop (id 4) of ada", for the confirmation and the note.
fn describe(key: &PublicKey, username: &str) -> String {
    format!("SSH key {} (id {}) of {username}", key.title, key.id)
}

/// An id the account's listing does not show, for the refusal: whose keys were looked at, the
/// id, and how the listing the hint names reaches this instance.
struct NotListed<'a> {
    username: &'a str,
    id: KeyId,
    reach: support::Reach<'a>,
}

impl NotListed<'_> {
    /// Refused before anything is deleted.
    fn error(&self) -> Error {
        Error::new(ErrorKind::ResourceNotFound {
            kind: Resource::Key,
            id: self.id.to_string(),
            slug: None,
            org: None,
            server_message: None,
        })
        .with_hint(self.hint())
    }

    /// As Forgejo's refusal of the delete says. The server's request stays on it.
    fn not_theirs(&self, e: Error) -> Error {
        self.error().with_ctx(*e.ctx).with_hint(self.hint())
    }

    /// Where the account's keys are listed. Principal (certificate) keys are not in that
    /// listing, so they are deleted in the site administration UI instead.
    fn hint(&self) -> String {
        format!(
            "{} has no SSH key with that id; list theirs with `{}` (a principal key is not \
             listed: remove it in the site administration UI)",
            self.username,
            self.reach.command("admin user key list").operand(self.username)
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const KEYS: &str = r#"[{"id":4,"title":"laptop","key":"ssh-ed25519 AAAA ada@laptop","fingerprint":"SHA256:x"}]"#;

    /// Bug this prevents: an id copied from another account's listing deleting that account's
    /// key (Forgejo skips its owner check when the named account is a site administrator), or
    /// reading as "no such account". Refused before any request, naming the listing.
    #[test]
    fn another_users_key_id_is_refused_naming_the_listing() {
        let fake = t::on(t::transport(), "GET", "/api/v1/users/ada/keys", t::one_page(KEYS));
        let fake = t::on(
            fake,
            "DELETE",
            "/api/v1/admin/users/ada/keys/9",
            Canned::json(403, r#"{"message":"You do not have access to this key"}"#),
        );
        let fake = Arc::new(t::on(fake, "DELETE", "/api/v1/admin/users/ada/keys/4", t::empty()));
        let (result, _) = t::run_captured(
            &["admin", "user", "key", "delete", "ada", "9", "--yes"],
            Arc::clone(&fake),
            t::checkout,
        );
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 5, "{e}");
        let hint = e.ctx.hint.as_deref().unwrap_or_default();
        assert!(hint.contains("`fjo admin user key list ada --host forge.test`"), "{hint}");
        // Refused before any request: Forgejo skips its owner check for an administrator account.
        assert!(t::calls(&fake, "DELETE", "/api/v1/admin/users/ada/keys/9").is_empty());

        let (result, _) = t::run_captured(
            &["admin", "user", "key", "delete", "ada", "4", "--yes"],
            Arc::clone(&fake),
            t::checkout,
        );
        result.unwrap();
        assert_eq!(t::calls(&fake, "DELETE", "/api/v1/admin/users/ada/keys/4").len(), 1);
    }

    /// A 403 that is not about the key (not a site administrator) is left as it is, not
    /// reported as a missing key.
    #[test]
    fn a_403_for_not_being_an_admin_is_not_a_missing_key() {
        let fake = t::on(t::transport(), "GET", "/api/v1/users/ada/keys", t::one_page(KEYS));
        let fake = Arc::new(t::on(
            fake,
            "DELETE",
            "/api/v1/admin/users/ada/keys/4",
            Canned::json(403, r#"{"message":"user must be site admin"}"#),
        ));
        let (result, _) = t::run_captured(
            &["admin", "user", "key", "delete", "ada", "4", "--yes"],
            fake,
            t::checkout,
        );
        let e = result.unwrap_err();
        // Explained as the admin requirement it is, not as a missing key.
        assert!(!matches!(e.kind(), forgejo_core::ErrorKind::ResourceNotFound { .. }), "{e:?}");
    }

    /// The key is read through the shared value-file reader, so `-` and a path behave as they do
    /// for `user ssh-key add`, and lands on the named account with its comment as the title.
    #[test]
    fn add_reads_the_key_through_value_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("id.pub");
        std::fs::write(&path, "ssh-ed25519 AAAAC3Nz ada@laptop\n").unwrap();
        let created = r#"{"id":5,"title":"ada@laptop","fingerprint":"SHA256:y"}"#;
        let fake = Arc::new(t::on(
            t::transport(),
            "POST",
            "/api/v1/admin/users/ada/keys",
            Canned::json(201, created),
        ));
        let file = path.display().to_string();
        let (result, out) = t::run_captured(
            &["admin", "user", "key", "add", "ada", &file],
            Arc::clone(&fake),
            t::checkout,
        );
        result.unwrap();
        assert_eq!(
            t::body(&fake, "POST", "/api/v1/admin/users/ada/keys"),
            serde_json::json!({
                "key": "ssh-ed25519 AAAAC3Nz ada@laptop",
                "title": "ada@laptop",
                "read_only": false,
            })
        );
        assert!(out.contains("SHA256:y"), "{out}");

        let missing = dir.path().join("nope.pub").display().to_string();
        let (result, _) =
            t::run_captured(&["admin", "user", "key", "add", "ada", &missing], fake, t::checkout);
        assert!(result.unwrap_err().to_string().starts_with("<FILE> "));
    }
}
