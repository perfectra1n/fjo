//! `fjo user ssh-key view`, `fjo user gpg-key view|token|verify`.
//!
//! # Proving a GPG key is yours
//!
//! Forgejo marks a GPG key verified once you sign a token it hands out with that key. That is three
//! steps with `gpg` in the middle, and one pipe:
//!
//! ```text
//! fjo user gpg-key token | gpg -a --default-key KEY-ID --detach-sig | fjo user gpg-key verify KEY-ID -
//! ```
//!
//! `verify` finds the key first. Forgejo answers a key you do not have with a bare 500, takes the
//! zeros off the front of the id it is given (so a key whose id starts with one is never found),
//! and, given a subkey's id, marks the subkey verified and leaves the key itself as it was.

use std::fmt;
use std::str::FromStr;

use clap::Args as ClapArgs;
use forgejo_client::{Api, query};
use forgejo_core::dry_run::shell_word;
use forgejo_core::error::{Error, ErrorKind, Result};
use forgejo_core::http::redact;
use forgejo_model::{GpgKey, PublicKey, VerifyGpgKeyOption};
use futures::TryStreamExt;

use crate::args::Refusal;
use crate::cmd::support::render::{Blank, YesNo};
use crate::cmd::support::resolve::{Matching, Miss, Noun, pick};
use crate::cmd::support::{self, Emit, FileArg, Shape, WebUrl};
use crate::runtime::Runtime;

/// A key as typed: its numeric id, as `list` prints it, or its name (an SSH key's title, a GPG
/// key's key id). Which one it is, is decided against the keys there are ([`find`]): a title can
/// be all digits, and a GPG key id can be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyRef(String);

impl KeyRef {
    /// The value read as a numeric id, when it is all digits.
    fn id(&self) -> Option<i64> {
        self.0.bytes().all(|b| b.is_ascii_digit()).then(|| self.0.parse().ok()).flatten()
    }
}

impl FromStr for KeyRef {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Refusal> {
        if s.is_empty() {
            return Err(Refusal::new("a key is named by its id or its title, not an empty value"));
        }
        Ok(Self(s.to_owned()))
    }
}

impl fmt::Display for KeyRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A GPG key id as `gpg --list-keys --keyid-format long` prints it: 16 hex digits, stored
/// upper-case as Forgejo reports it. A short 8-digit id is refused: it is ambiguous by design, and
/// Forgejo verifies against the long one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpgKeyId(String);

impl GpgKeyId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for GpgKeyId {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Refusal> {
        let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
        if hex.len() == 16 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            Ok(Self(hex.to_ascii_uppercase()))
        } else {
            Err(Refusal::new(format!(
                "{s:?} is not a GPG key id; give the 16 hex digits `gpg --list-keys --keyid-format \
                 long` prints"
            )))
        }
    }
}

impl fmt::Display for GpgKeyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, ClapArgs)]
pub struct KeyViewArgs {
    /// The key's id, as `list` prints it, or its title
    #[arg(value_name = "ID | TITLE")]
    pub key: KeyRef,
}

#[derive(Debug, ClapArgs)]
pub struct GpgViewArgs {
    /// The key's id, as `list` prints it, or its GPG key id
    #[arg(value_name = "ID | KEY-ID")]
    pub key: KeyRef,
}

#[derive(Debug, ClapArgs)]
pub struct GpgVerifyArgs {
    /// The GPG key id (16 hex digits), as `gpg --list-keys --keyid-format long` shows it
    #[arg(value_name = "KEY-ID")]
    pub key_id: GpgKeyId,
    /// The armoured signature of `fjo user gpg-key token`'s output; `-` (or a pipe) reads stdin
    #[arg(value_name = "SIGNATURE-FILE")]
    pub signature: Option<FileArg>,
}

/// SSH key titles, as resolution messages say them.
const SSH_KEY: Noun =
    Noun { one: "SSH key", many: "SSH keys", called: "titled", keys: "titles", field: "title" };
/// GPG keys, which have no title: they are called by their key id.
const GPG_KEY: Noun = Noun {
    one: "GPG key",
    many: "GPG keys",
    called: "with key id",
    keys: "key ids",
    field: "key_id",
};

/// Your SSH keys, from `/user/keys`.
async fn my_ssh_keys(api: &Api) -> Result<Vec<PublicKey>> {
    api.user().current_list_keys(&query::UserCurrentListKeysQuery::default()).try_collect().await
}

/// Your GPG keys, from `/user/gpg_keys`.
async fn my_gpg_keys(api: &Api) -> Result<Vec<GpgKey>> {
    api.user()
        .current_list_gpg_keys(&query::UserCurrentListGpgKeysQuery::default())
        .try_collect()
        .await
}

/// Which of your keys a lookup is among: the words its refusal uses, and the `fjo` subcommand that
/// lists them.
struct Keys {
    noun: Noun,
    list: &'static str,
}

const SSH_KEYS: Keys = Keys { noun: SSH_KEY, list: "user ssh-key list" };
const GPG_KEYS: Keys = Keys { noun: GPG_KEY, list: "user gpg-key list" };

/// The one item `key` names in `items`. All digits is tried as an id first, then as a name (an
/// SSH key may be titled `2024`); with `name_first` (a GPG key id's 16 hex digits, which can be
/// all digits too) the name is tried first. A name matches under the name-matching rule: case
/// ignored, an exact match wins. `reach` is how the listing a refusal names reaches this
/// instance.
fn find<'a, T>(
    items: &'a [T],
    key: &KeyRef,
    keys: &Keys,
    reach: &support::Reach<'_>,
    name_first: bool,
    id_of: impl Fn(&T) -> i64,
    name_of: impl Fn(&T) -> &str,
) -> Result<&'a T> {
    let by_name = || pick(items, &key.0, &name_of, Matching::IgnoreCase);
    if name_first && let Ok(hit) = by_name() {
        return Ok(hit);
    }
    if let Some(hit) = key.id().and_then(|id| items.iter().find(|k| id_of(k) == id)) {
        return Ok(hit);
    }
    let typed = redact::name(&key.0);
    by_name().map_err(|miss| match (key.id(), miss) {
        (Some(id), Miss::None { .. }) => support::usage(format!(
            "you have no {} with id or {} {id}; list yours with `{}`",
            keys.noun.one,
            keys.noun.called,
            reach.command(keys.list)
        )),
        // Keys cannot be renamed, so the shared "rename or delete one by its id" advice does not
        // fit: the way out is to name the one you mean by its id.
        (_, Miss::Ambiguous { hits }) => support::usage(format!(
            "you have {} {} {} {typed:?} (ids {}); Forgejo does not require {} to be unique, and fjo \
             will not guess which you meant: name one by its id instead",
            hits.len(),
            keys.noun.many,
            keys.noun.called,
            hits.iter().map(|k| id_of(k).to_string()).collect::<Vec<_>>().join(", "),
            keys.noun.keys,
        )),
        (None, miss @ Miss::None { .. }) => {
            miss.into_error(keys.noun, &key.0, &"your account", "", |k| id_of(k).to_string())
        }
    })
}

pub async fn ssh_view(
    emit: &mut Emit,
    api: &Api,
    args: &KeyViewArgs,
    reach: &support::Reach<'_>,
) -> Result<()> {
    let keys = my_ssh_keys(api).await?;
    let key =
        find(&keys, &args.key, &SSH_KEYS, reach, false, |k| k.id.get(), |k| k.title.as_str())?;
    emit.detail(
        support::to_value(key)?,
        vec![
            ("id".to_owned(), key.id.to_string()),
            ("title".to_owned(), key.title.clone()),
            ("type".to_owned(), key.key.split_whitespace().next().unwrap_or_default().to_owned()),
            ("fingerprint".to_owned(), key.fingerprint.clone()),
            (
                "read only".to_owned(),
                support::render::yes_no(key.read_only, YesNo::YesNo).to_owned(),
            ),
            ("added".to_owned(), support::render::ago(key.created_at.as_ref(), Blank::Empty)),
            ("key".to_owned(), key.key.clone()),
        ],
    )
}

/// The GPG key `wanted` names among `keys`, the primary keys of an account.
fn find_gpg<'a>(
    keys: &'a [GpgKey],
    wanted: &KeyRef,
    reach: &support::Reach<'_>,
) -> Result<&'a GpgKey> {
    // A value with a GPG key id's shape (16 hex digits, `0x` allowed, as `verify` takes it) is
    // looked up as one first, in the spelling Forgejo reports.
    let gpg_id = wanted.0.parse::<GpgKeyId>().ok();
    let found = |miss: &KeyRef| {
        find(keys, miss, &GPG_KEYS, reach, gpg_id.is_some(), |k| k.id, |k| k.key_id.as_str())
    };
    let Some(GpgKeyId(id)) = &gpg_id else { return found(wanted) };
    // A subkey's id (what `gpg --default-key` often signs with) finds the primary key holding it.
    let primary = keys.iter().find(|k| k.key_id.eq_ignore_ascii_case(id));
    let holds = |k: &&GpgKey| k.subkeys.iter().any(|sub| sub.key_id.eq_ignore_ascii_case(id));
    match primary.or_else(|| keys.iter().find(holds)) {
        Some(key) => Ok(key),
        None => found(&KeyRef(id.clone())),
    }
}

pub async fn gpg_view(
    emit: &mut Emit,
    api: &Api,
    args: &GpgViewArgs,
    reach: &support::Reach<'_>,
) -> Result<()> {
    let keys = my_gpg_keys(api).await?;
    let key = find_gpg(&keys, &args.key, reach)?;
    let emails: Vec<String> = key
        .emails
        .iter()
        .map(|e| if e.verified { e.email.clone() } else { format!("{} (unverified)", e.email) })
        .collect();
    emit.detail(
        support::to_value(key)?,
        vec![
            ("id".to_owned(), key.id.to_string()),
            ("key id".to_owned(), key.key_id.clone()),
            ("emails".to_owned(), emails.join(", ")),
            ("verified".to_owned(), support::render::yes_no(key.verified, YesNo::YesNo).to_owned()),
            ("can sign".to_owned(), support::render::yes_no(key.can_sign, YesNo::YesNo).to_owned()),
            ("added".to_owned(), support::render::ago(key.created_at.as_ref(), Blank::Empty)),
            ("expires".to_owned(), support::render::ago(key.expires_at.as_ref(), Blank::Empty)),
        ],
    )
}

/// The token to sign, alone on stdout so it can be piped straight into `gpg`.
pub async fn gpg_token(emit: &mut Emit, api: &Api) -> Result<()> {
    let token = api.user().get_verification_token().await?;
    emit.line(token.trim())
}

/// The armour every detached signature `gpg -a` writes starts with.
const ARMOR: &str = "-----BEGIN PGP SIGNATURE-----";

pub async fn gpg_verify(
    rt: &Runtime,
    emit: &mut Emit,
    api: &Api,
    args: &GpgVerifyArgs,
    reach: &support::Reach<'_>,
) -> Result<()> {
    let signature = read_signature(args, reach)?;
    let keys = my_gpg_keys(api).await?;
    let key = find_gpg(&keys, &KeyRef(args.key_id.0.clone()), reach)?;
    if key.key_id.starts_with('0') {
        return Err(support::usage(format!(
            "Forgejo's API cannot verify GPG key {}: it drops the zeros a key id starts with, and \
             then does not find the key. Verify it on the web page of your keys: {}",
            key.key_id,
            WebUrl::root(rt).segment("user")?.segment("settings")?.segment("keys")?.as_str(),
        )));
    }
    let body =
        VerifyGpgKeyOption { key_id: key.key_id.clone(), armored_signature: Some(signature) };
    let sent = &body.key_id;
    let key = api.user().verify_gpg_key(&body).await?;
    if !key.verified {
        return Err(Error::new(ErrorKind::StateConflict {
            resource: Some(format!("GPG key {sent}")),
            state: Some("still not verified".to_owned()),
            server_message: String::new(),
        })
        .with_hint(format!(
            "Forgejo took the signature and did not mark the key verified; {}",
            recipe(&args.key_id, reach)
        )));
    }
    emit.done(&format!("verified GPG key {} (id {})", key.key_id, key.id));
    emit.detail(
        support::to_value(&key)?,
        vec![
            ("id".to_owned(), key.id.to_string()),
            ("key id".to_owned(), key.key_id.clone()),
            ("verified".to_owned(), support::render::yes_no(key.verified, YesNo::YesNo).to_owned()),
        ],
    )
}

/// The signature from its file, `-`, or a pipe; refused before any request when it is not an
/// armoured signature, and, with nothing to read, refused with the recipe that makes one.
fn read_signature(args: &GpgVerifyArgs, reach: &support::Reach<'_>) -> Result<String> {
    let signature = match &args.signature {
        Some(file) => support::value_file::read_value("SIGNATURE-FILE", file, Shape::Verbatim)?,
        None => support::value_file::read_piped(&recipe(&args.key_id, reach), Shape::Verbatim)?,
    };
    if signature.contains(ARMOR) {
        Ok(signature)
    } else {
        Err(support::usage(format!(
            "that is not an armoured signature (no {ARMOR} line); {}",
            recipe(&args.key_id, reach)
        )))
    }
}

/// How to make and send the signature, as one pipe, both `fjo` steps reaching this instance.
fn recipe(key_id: &GpgKeyId, reach: &support::Reach<'_>) -> String {
    let id = key_id.as_str();
    format!(
        "sign the token and pipe the signature in: `{} | gpg -a --default-key {} --detach-sig | \
         {}`",
        reach.command("user gpg-key token"),
        shell_word(id),
        reach.command("user gpg-key verify").operand(id).operand("-"),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing as t;

    const SSH: &str = r#"[{"id":4,"title":"laptop","key":"ssh-ed25519 AAAA a@b","fingerprint":"SHA256:l"},
                          {"id":9,"title":"desk","key":"ssh-ed25519 BBBB a@c","fingerprint":"SHA256:d"}]"#;

    #[test]
    fn a_key_is_an_id_when_all_digits_and_a_name_otherwise() {
        assert_eq!("42".parse::<KeyRef>().unwrap().id(), Some(42));
        assert_eq!("laptop".parse::<KeyRef>().unwrap().id(), None);
        assert_eq!("-3".parse::<KeyRef>().unwrap().id(), None);
        assert!("".parse::<KeyRef>().is_err());
        assert_eq!("0xabcdef0123456789".parse::<GpgKeyId>().unwrap().as_str(), "ABCDEF0123456789");
        assert!("abc".parse::<GpgKeyId>().is_err());
        // A short id is refused: ambiguous by design, and not what Forgejo verifies against.
        assert!("ABCDEF01".parse::<GpgKeyId>().is_err());
    }

    /// An SSH key titled with digits is reached by its title when no key has that id; a GPG key
    /// id of 16 digits is tried as a key id before as a database id.
    #[test]
    fn digits_fall_back_to_a_name_and_a_gpg_key_id_wins_first() {
        let ssh = r#"[{"id":4,"title":"2024","key":"ssh-ed25519 AAAA a@b"}]"#;
        let fake = Arc::new(t::on(t::transport(), "GET", "/api/v1/user/keys", t::one_page(ssh)));
        let (result, out) = t::run_captured(
            &["user", "ssh-key", "view", "2024", "--json", "id"],
            Arc::clone(&fake),
            t::checkout,
        );
        result.unwrap();
        assert!(out.contains("4"), "{out}");
        let (result, out) =
            t::run_captured(&["user", "ssh-key", "view", "4", "--json", "id"], fake, t::checkout);
        result.unwrap();
        assert!(out.contains("4"), "{out}");

        let gpg = r#"[{"id":1234567890123456,"key_id":"0000000000000007"},
                      {"id":7,"key_id":"1234567890123456"}]"#;
        let fake =
            Arc::new(t::on(t::transport(), "GET", "/api/v1/user/gpg_keys", t::one_page(gpg)));
        let (result, out) = t::run_captured(
            &["user", "gpg-key", "view", "1234567890123456", "--json", "id"],
            fake,
            t::checkout,
        );
        result.unwrap();
        assert_eq!(out.trim(), r#"{"id":7}"#, "the key id must win over the database id");
    }

    /// A subkey's id finds the primary key that holds it.
    #[test]
    fn a_subkey_id_finds_its_primary_key() {
        let gpg = r#"[{"id":7,"key_id":"ABCDEF0123456789",
                       "subkeys":[{"id":8,"key_id":"89ABCDEF01234567"}]}]"#;
        let fake =
            Arc::new(t::on(t::transport(), "GET", "/api/v1/user/gpg_keys", t::one_page(gpg)));
        let (result, out) = t::run_captured(
            &["user", "gpg-key", "view", "89abcdef01234567", "--json", "id"],
            fake,
            t::checkout,
        );
        result.unwrap();
        assert_eq!(out.trim(), r#"{"id":7}"#);
    }

    /// `0x`-prefixed and lower-case, as `verify` takes a key id, finds the key too.
    #[test]
    fn a_gpg_key_id_is_found_with_0x_and_in_any_case() {
        let gpg = r#"[{"id":7,"key_id":"ABCDEF0123456789"}]"#;
        let fake =
            Arc::new(t::on(t::transport(), "GET", "/api/v1/user/gpg_keys", t::one_page(gpg)));
        for key in
            ["0xABCDEF0123456789", "0xabcdef0123456789", "0XABCDEF0123456789", "abcdef0123456789"]
        {
            let (result, out) = t::run_captured(
                &["user", "gpg-key", "view", key, "--json", "id"],
                Arc::clone(&fake),
                t::checkout,
            );
            result.unwrap_or_else(|e| panic!("{key}: {e}"));
            assert_eq!(out.trim(), r#"{"id":7}"#, "{key}");
        }
    }

    #[test]
    fn view_by_title_and_by_id() {
        let fake = Arc::new(t::on(t::transport(), "GET", "/api/v1/user/keys", t::one_page(SSH)));
        for key in ["9", "desk", "DESK"] {
            let (result, out) = t::run_captured(
                &["user", "ssh-key", "view", key, "--json", "id,title"],
                Arc::clone(&fake),
                t::checkout,
            );
            result.unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&out).unwrap(),
                serde_json::json!({"id": 9, "title": "desk"}),
                "{key}"
            );
        }
        let (result, _) =
            t::run_captured(&["user", "ssh-key", "view", "nope"], Arc::clone(&fake), t::checkout);
        let e = result.unwrap_err();
        assert!(e.to_string().contains("desk, laptop"), "{e}");
    }

    /// `verify` takes the id in any case, and a subkey's, and sends the primary key's as Forgejo
    /// spells it: given a subkey's, Forgejo would leave the key itself unverified.
    #[test]
    fn verify_posts_key_id_and_signature() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sig.asc");
        let sig = "-----BEGIN PGP SIGNATURE-----\n\nabc\n-----END PGP SIGNATURE-----\n";
        std::fs::write(&path, sig).unwrap();
        let keys = r#"[{"id":3,"key_id":"ABCDEF0123456789",
                        "subkeys":[{"id":4,"key_id":"89ABCDEF01234567"}]},
                       {"id":5,"key_id":"0BCDEF0123456789"}]"#;
        let file = path.display().to_string();
        let verify = |key: &str| {
            let fake = t::on(t::transport(), "GET", "/api/v1/user/gpg_keys", t::one_page(keys));
            let fake = Arc::new(t::on(
                fake,
                "POST",
                "/api/v1/user/gpg_key_verify",
                Canned::json(200, r#"{"id":3,"key_id":"ABCDEF0123456789","verified":true}"#),
            ));
            let argv = ["user", "gpg-key", "verify", key, &file];
            let (result, _) = t::run_captured(&argv, Arc::clone(&fake), t::checkout);
            (result, fake)
        };
        for key in ["abcdef0123456789", "0x89ABCDEF01234567"] {
            let (result, fake) = verify(key);
            result.unwrap();
            assert_eq!(
                t::body(&fake, "POST", "/api/v1/user/gpg_key_verify"),
                serde_json::json!({"key_id": "ABCDEF0123456789", "armored_signature": sig})
            );
        }
        let forge = t::on(t::transport(), "GET", "/api/v1/user/gpg_keys", t::one_page(keys));
        let answer = r#"{"id":3,"key_id":"ABCDEF0123456789","verified":true}"#;
        let answer = Canned::json(200, answer);
        let forge = Arc::new(t::on(forge, "POST", "/api/v1/user/gpg_key_verify", answer));
        let argv = ["user", "gpg-key", "verify", "ABCDEF0123456789", &file, "--jq", ".verified"];
        let (result, out) = t::run_captured(&argv, forge, t::checkout);
        result.unwrap();
        assert_eq!(out.trim(), "true");

        // Forgejo answers a key you do not have, and one whose id starts with a zero, with a 500.
        for (key, says) in [
            ("FFFFFFFFFFFFFFFF", "it has: 0BCDEF0123456789, ABCDEF0123456789"),
            ("0BCDEF0123456789", "https://forge.test/user/settings/keys"),
        ] {
            let (result, fake) = verify(key);
            let e = result.unwrap_err();
            assert_eq!(e.exit_code(), 2, "{e}");
            assert!(e.to_string().contains(says), "{e}");
            assert!(fake.calls().iter().all(|c| c.method == "GET"), "{key}: {:?}", fake.calls());
        }
    }

    /// Bug this prevents: "verified GPG key" and exit 0 for a key the server says is not.
    #[test]
    fn a_key_the_server_leaves_unverified_is_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sig.asc");
        std::fs::write(&path, format!("{}\n\nabc\n", super::ARMOR)).unwrap();
        let file = path.display().to_string();
        for answer in [
            r#"{"id":3,"key_id":"ABCDEF0123456789","verified":false}"#,
            r#"{"id":3,"key_id":"ABCDEF0123456789"}"#,
        ] {
            let keys = r#"[{"id":3,"key_id":"ABCDEF0123456789"}]"#;
            let fake = t::on(t::transport(), "GET", "/api/v1/user/gpg_keys", t::one_page(keys));
            let answer = Canned::json(200, answer);
            let fake = t::on(fake, "POST", "/api/v1/user/gpg_key_verify", answer);
            let argv = ["user", "gpg-key", "verify", "ABCDEF0123456789", &file];
            let (result, out) = t::run_captured(&argv, Arc::new(fake), t::checkout);
            let e = result.unwrap_err();
            assert_eq!(e.exit_code(), 1, "{e:?}");
            assert!(e.to_string().contains("ABCDEF0123456789 is still not verified"), "{e}");
            assert!(e.ctx.hint.as_deref().is_some_and(|h| h.contains("gpg-key token")), "{e:?}");
            assert!(out.is_empty(), "{out}");
        }
    }

    #[test]
    fn a_non_armored_signature_is_refused_before_any_request() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sig.txt");
        std::fs::write(&path, "not a signature\n").unwrap();
        let fake = Arc::new(t::transport());
        let file = path.display().to_string();
        let (result, _) = t::run_captured(
            &["user", "gpg-key", "verify", "ABCDEF0123456789", &file],
            Arc::clone(&fake),
            t::checkout,
        );
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("fjo user gpg-key token --host forge.test | gpg -a"), "{e}");
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    }

    /// With nothing piped and no file, the refusal is the recipe, never a wait on a terminal.
    #[test]
    fn verify_without_a_signature_prints_the_recipe() {
        let id: GpgKeyId = "ABCDEF0123456789".parse().unwrap();
        let mut g = crate::global::GlobalOpts::default();
        let r = recipe(&id, &support::Reach::of(&g));
        assert!(r.contains("--default-key ABCDEF0123456789"), "{r}");
        assert!(r.contains("fjo user gpg-key verify -- ABCDEF0123456789 -"), "{r}");
        // Both fjo steps reach the instance the command ran against.
        g.host = Some("forge.test".to_owned());
        let r = recipe(&id, &support::Reach::of(&g));
        assert!(r.contains("fjo user gpg-key token --host forge.test |"), "{r}");
        assert!(
            r.contains("| fjo user gpg-key verify --host forge.test -- ABCDEF0123456789 -"),
            "{r}"
        );
    }
}
