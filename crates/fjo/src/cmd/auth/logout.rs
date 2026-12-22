//! `fjo auth logout` — forget a credential, from wherever it is.

use clap::Args as ClapArgs;
use forgejo_core::Result;
use forgejo_core::config::secrets::KEYRING_SERVICE;
use forgejo_core::config::{Credentials, HostEntry, HostKey, Hosts, Origin};
use forgejo_core::error::{ErrorKind, WarningFix};

use super::common::{self, Setup};
use crate::args::YesArg;
use crate::cmd::support;
use crate::cmd::support::Emit;
use crate::global::GlobalOpts;

#[derive(Debug, ClapArgs)]
#[command(after_long_help = LONG_HELP)]
pub struct Args {
    #[command(flatten)]
    pub yes: YesArg,
}

const LONG_HELP: &str = "\
Remove a saved login and its stored token.

Environment tokens cannot be removed by fjo. Unset FJO_TOKEN or FORGEJO_TOKEN
in your shell if needed.

  fjo auth logout --host git.example.org
  fjo auth logout --host git.example.org --login ci-bot --yes";

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let mut setup = Setup::load()?;
    // `--host` spelled exactly as `hosts.toml` saves a host is that host (`Hosts::resolve`): how
    // one of two names saved for the one instance, which any other spelling of it refuses, is
    // removed.
    let key = setup.choose(globals)?.host;
    // No runtime here, so the host's `prompt` setting is adopted by hand.
    crate::session::adopt_host_prompt(setup.config.prompt(Some(key.as_str())));
    // A saved host with no login (written by hand, or left by an older fjo) has nothing to log
    // out; logging out of it removes the entry, which is how every advice to remove one says to.
    // One adopted from the environment for this run was never saved: nothing is removed.
    let bare = setup.hosts.get(&key).filter(|h| h.logins.is_empty()).map(|h| h.origin);
    match (bare, &globals.login) {
        (Some(Origin::File), None) => return remove_bare_host(globals, args, &mut setup, &key),
        (Some(Origin::Env), None) => return nothing_saved(globals, &key),
        (Some(_) | None, _) => {}
    }
    let login = setup.hosts.resolve_login(&key, globals.login.as_deref())?;
    // Before the keyring forgets its part of what would stay in the file.
    setup.hosts.may_save()?;
    support::confirm(args.yes, support::Action::Question(&format!("Log {login} out of {key}?")))?;

    let mut creds = setup.credentials(&key, forgejo_core::config::EnvSecrets::default());
    let settings = setup.hosts.get(&key).map(HostEntry::token_settings_url);
    let Removed { login: removed, host: host_gone } =
        remove(&mut creds, &mut setup.hosts, &key, &login)?;

    warn_what_is_left(&mut creds, &key, &login, settings.as_deref());

    warn_if_token_exported();

    let mut out = Emit::plain(globals);
    if removed {
        out.line(&format!("Logged {login} out of {key}"))?;
    } else {
        // Idempotent on purpose: `auth logout` in a teardown script must not fail because an
        // earlier run already did the job.
        out.line(&format!("No login {login} was recorded for {key}; nothing to remove"))?;
    }
    if host_gone {
        out.line(&format!("{key} had no other logins and was removed from hosts.toml"))?;
    }
    Ok(())
}

/// What a logout took out of `hosts.toml`.
struct Removed {
    login: bool,
    /// The host as well, which had no other login.
    host: bool,
}

/// Removes `login` of `key`, and every credential filed for it.
fn remove(
    creds: &mut Credentials<'_>,
    hosts: &mut Hosts,
    key: &HostKey,
    login: &str,
) -> Result<Removed> {
    // `forget` before `remove_login`, not after: the file store finds the token *through* the
    // login entry, so deleting the entry first would leave the token behind in `hosts.toml` —
    // a logout that leaves the secret on disk.
    creds.forget(hosts, key, login)?;
    let removed = hosts.remove_login(key, login)?;

    // A host with no logins left is not a host anyone is authenticated to. Keeping the shell of
    // one means `resolve_host` can still pick it and every command then fails with an
    // authentication error instead of `no Forgejo host is set up yet`.
    let host_gone = hosts.get(key).is_some_and(|h| h.logins.is_empty());
    if host_gone {
        hosts.remove_host(key);
    }
    hosts.save_if_dirty()?;
    // Again, for a session that another fjo renewed since the first time; not a keyring that did
    // not answer then.
    if creds.warnings().is_empty() {
        creds.forget_in_keyring(hosts, key, login)?;
    }
    Ok(Removed { login: removed, host: host_gone })
}

/// What `creds` could not remove: a keyring that does not answer keeps what it holds.
fn warn_what_is_left(
    creds: &mut Credentials<'_>,
    key: &HostKey,
    login: &str,
    settings: Option<&str>,
) {
    for kind in creds.take_warnings() {
        let kept = matches!(kind, ErrorKind::KeyringUnavailable { .. });
        let warning = forgejo_core::Error::new(kind).on_instance(key.as_str());
        common::warn(&if kept {
            warning.with_hint(format!(
                "a credential the keyring holds for {login} on {key} is still there: delete the \
                 entry {KEYRING_SERVICE}:{login}@{key} in it, or a token at {}",
                settings.unwrap_or_default()
            ))
        } else {
            warning
        });
    }
}

/// A token in the environment outlives any logout: say so, since fjo keeps using it.
fn warn_if_token_exported() {
    let exported: Vec<String> = forgejo_core::config::secrets::TOKEN_VARS
        .iter()
        .filter(|v| common::env().get(v).is_some())
        .map(|v| (*v).to_owned())
        .collect();
    if !exported.is_empty() {
        common::warn(&forgejo_core::Error::new(token_still_exported(exported)));
    }
}

/// `fjo auth logout` for a host adopted from the environment for this run: no login is saved for
/// it and `hosts.toml` never held it, so nothing is removed or written; the token it was adopted
/// for is still exported, which is what to clear.
fn nothing_saved(globals: &GlobalOpts, key: &HostKey) -> Result<()> {
    warn_if_token_exported();
    Emit::plain(globals).line(&format!(
        "No login was saved for {key}, which the environment names; nothing to remove"
    ))?;
    Ok(())
}

/// `fjo auth logout --host` for a saved host with no login: removes its entry from `hosts.toml`,
/// after the same confirmation as a logout, with any credential its `active_login` names.
fn remove_bare_host(
    globals: &GlobalOpts,
    args: &Args,
    setup: &mut Setup,
    key: &HostKey,
) -> Result<()> {
    setup.hosts.may_save()?;
    let question = format!("Remove {key}, which has no logins, from hosts.toml?");
    support::confirm(args.yes, support::Action::Question(&question))?;
    let mut creds = setup.credentials(key, forgejo_core::config::EnvSecrets::default());
    let entry = setup.hosts.get(key);
    let settings = entry.map(HostEntry::token_settings_url);
    let login = entry.and_then(|h| h.active_login.clone()).unwrap_or_default();
    forget_bare_host(&mut creds, &mut setup.hosts, key)?;
    setup.hosts.save_if_dirty()?;
    warn_what_is_left(&mut creds, key, &login, settings.as_deref());
    Emit::plain(globals).line(&format!("{key} had no logins and was removed from hosts.toml"))?;
    Ok(())
}

/// The warning for token variables, `vars`, still exported after a logout: fjo keeps using
/// them, and only the shell that set them can clear them.
pub(crate) fn token_still_exported(vars: Vec<String>) -> ErrorKind {
    ErrorKind::Warning {
        problem: format!(
            "a token is still exported in your environment ({}), and fjo keeps using it: no \
             process can unset a variable in its parent shell",
            vars.join(" and ")
        ),
        fix: WarningFix::Unset(vars),
    }
}

/// Removes `key`, a saved host with no login, after forgetting whatever is filed under the login
/// its `active_login` still names (an older fjo's, or one written by hand): nothing else names
/// that credential once the entry is gone. A store with nothing filed under it has nothing to
/// forget, which is no failure.
fn forget_bare_host(creds: &mut Credentials<'_>, hosts: &mut Hosts, key: &HostKey) -> Result<()> {
    if let Some(login) = hosts.get(key).and_then(|h| h.active_login.clone()) {
        creds.forget(hosts, key, &login)?;
    }
    hosts.remove_host(key);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use forgejo_core::config::secrets::{CredStore, FakeKeyring, Token};
    use forgejo_core::config::{CredentialStore, Credentials, Hosts, MapEnv, Slot};
    use forgejo_core::error::TokenSource;
    use secrecy::SecretString;

    use super::*;

    /// A keyring another fjo files `me`'s renewed session in, once, right after it was emptied.
    struct Renewed {
        held: Rc<RefCell<Vec<Slot>>>,
        renewed: RefCell<bool>,
    }

    impl CredStore for Renewed {
        fn kind(&self) -> CredentialStore {
            CredentialStore::Keyring
        }
        fn get(&self, _: &HostKey, _: &str, _: Slot, _: &Hosts) -> Result<Option<Token>> {
            Ok(None)
        }
        fn set(
            &self,
            _: &HostKey,
            _: &str,
            _: Slot,
            _: &SecretString,
            _: &mut Hosts,
        ) -> Result<TokenSource> {
            unreachable!("a logout files nothing")
        }
        fn delete(&self, _: &HostKey, _: &str, slot: Slot, _: &mut Hosts) -> Result<()> {
            self.held.borrow_mut().retain(|s| *s != slot);
            if !self.renewed.replace(true) {
                self.held.borrow_mut().push(slot);
            }
            Ok(())
        }
    }

    /// Bug this prevents: a session renewed by another fjo while this one logs out, filed in the
    /// keyring between the moment it was emptied and the one `hosts.toml` was saved, and left
    /// there.
    #[test]
    fn a_session_renewed_during_the_logout_is_forgotten_too() {
        let dir = tempfile::tempdir().unwrap();
        let mut hosts = Hosts::load_at(&dir.path().join("hosts.toml")).unwrap();
        let key = hosts.add_host("git.example.org").unwrap().name.clone();
        hosts.add_login(&key, "me", None, vec![], Some("oauth2")).unwrap();
        hosts.save().unwrap();
        let held = Rc::new(RefCell::new(vec![Slot::Api]));
        let keyring = Renewed { held: Rc::clone(&held), renewed: RefCell::default() };
        let env = MapEnv::new();
        let mut creds = Credentials::new(&env).with_keyring(Box::new(keyring));
        let removed = remove(&mut creds, &mut hosts, &key, "me").unwrap();
        assert!(removed.login && removed.host);
        assert!(held.borrow().is_empty(), "{:?}", held.borrow());
    }

    /// Bug this prevents: logging out a saved host with no login (by `--host`, as every advice to
    /// remove one says) removing its entry but leaving a token an older fjo filed under the
    /// entry's `active_login` in the keyring, where nothing names it any more.
    #[test]
    fn removing_a_host_with_no_login_forgets_its_active_logins_credential() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.toml");
        let text = "[[hosts]]\nname = \"bare.example\"\nurl = \"https://bare.example\"\n\
                    active_login = \"me\"\n\n\
                    [[hosts]]\nname = \"none.example\"\nurl = \"https://none.example\"\n";
        std::fs::write(&path, text).unwrap();
        let mut hosts = Hosts::load_at(&path).unwrap();
        let env = MapEnv::new();
        let keyring = FakeKeyring::new().holding("bare.example", "me", Slot::Api, "planted");
        let mut creds = Credentials::new(&env)
            .with_preference(CredentialStore::Keyring)
            .with_keyring(Box::new(keyring));
        for name in ["bare.example", "none.example"] {
            let key = hosts.lookup(name).unwrap();
            forget_bare_host(&mut creds, &mut hosts, &key).expect(name);
            assert!(hosts.get(&key).is_none(), "{name}");
        }

        let key = hosts.add_host("bare.example").unwrap().name.clone();
        hosts.add_login(&key, "me", None, vec![], None).unwrap();
        assert!(creds.token(&mut hosts, &key, "me").unwrap().is_none(), "the token was left");
    }
}
