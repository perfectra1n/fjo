//! `fjo auth switch` — change which host and login every other command defaults to.

use clap::Args as ClapArgs;
use forgejo_core::Result;
use forgejo_core::config::HostKey;

use super::common::{self, Setup};
use crate::cmd::support;
use crate::cmd::support::Emit;
use crate::global::GlobalOpts;

#[derive(Debug, ClapArgs)]
#[command(after_long_help = LONG_HELP)]
pub struct Args {}

const LONG_HELP: &str = "\
Change the active host, login, or both.

Prompts when several choices are available. Without a terminal, specify --host
or --login to resolve an ambiguous choice. The updated hosts.toml uses 0600 permissions.

  fjo auth switch                                  # pick interactively
  fjo auth switch --host git.example.org
  fjo auth switch --login ci-bot
  fjo auth switch --host git.example.org --login ci-bot";

pub fn run(globals: &GlobalOpts, _args: &Args) -> Result<()> {
    let mut setup = Setup::load()?;

    let hosts = setup.hosts.keys();
    if hosts.is_empty() {
        return Err(forgejo_core::Error::new(forgejo_core::ErrorKind::NoHostConfigured));
    }

    // An explicit --host still goes through `resolve_host` so a typo gets `UnknownHost`, whose
    // message lists the hosts that do exist.
    let key = match globals.host.as_deref() {
        Some(h) => setup.hosts.resolve_host(Some(h), common::env())?,
        None => {
            let chosen = support::interact::choose(
                support::interact::may_prompt_for(&setup.config, None),
                "Which host?",
                "--host",
                hosts.iter().map(ToString::to_string).collect(),
            )?;
            picked(hosts, &chosen)?
        }
    };
    common::same_host(globals, &setup.hosts, &key)?;
    crate::runtime::settle_on(&setup.hosts, &key);

    let logins: Vec<String> = setup
        .hosts
        .get(&key)
        .map(|h| h.logins.iter().map(|l| l.user.clone()).collect())
        .unwrap_or_default();
    if logins.is_empty() {
        return Err(support::usage(format!(
            "no logins are recorded for {key}; run `{}` first",
            forgejo_core::error::render::login_command(&key.to_string(), "")
        )));
    }

    let login = match globals.login.as_deref() {
        Some(u) => setup.hosts.resolve_login(&key, Some(u))?,
        None => support::interact::choose(
            support::interact::may_prompt_for(&setup.config, Some(key.as_str())),
            &format!("Which login on {key}?"),
            "--login",
            logins,
        )?,
    };

    setup.hosts.set_active(&key)?;
    setup.hosts.select_login(&key, &login)?;
    setup.hosts.save_if_dirty()?;

    Emit::plain(globals).line(&format!("Active account is now {login} on {key}"))
}

/// The host behind a label of the picker: the one of `hosts` it was made from. Read back from the
/// text, `host:443` of an instance on http would be `host`.
fn picked(hosts: Vec<HostKey>, label: &str) -> Result<HostKey> {
    hosts
        .into_iter()
        .find(|key| key.as_str() == label)
        .ok_or_else(|| support::usage(format!("{label} is not one of the configured hosts")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: the picker switching to `h`, over https, when `h:443`, over http, was
    /// chosen.
    #[test]
    fn the_picked_host_is_the_one_on_the_list() {
        let mut hosts = forgejo_core::config::Hosts::empty_at("/nonexistent/hosts.toml".as_ref());
        for url in ["https://h.example", "http://h.example:443", "https://h.example:80"] {
            hosts.add_host(url).unwrap();
        }
        let keys = hosts.keys();
        assert_eq!(keys.len(), 3);
        for key in &keys {
            assert_eq!(&picked(keys.clone(), key.as_str()).unwrap(), key);
        }
    }
}
