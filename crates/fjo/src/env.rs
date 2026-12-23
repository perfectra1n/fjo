//! The process environment as fjo reads it, and the last-resort host it may name.
//!
//! The runner sets every variable of a Forgejo Actions job twice, as `FORGEJO_X` and, for
//! workflows written for GitHub, as `GITHUB_X`; fjo reads the Forgejo name only, except to tell
//! whose token `FORGEJO_TOKEN` is ([`holds_the_jobs_own_token`]).
//!
//! `FJ_FALLBACK_HOST` and, inside Forgejo Actions, `FORGEJO_SERVER_URL` name an instance, but not
//! the way `FORGEJO_HOST` does: that one outranks the checkout and `hosts.toml`. What each may do
//! is decided in [`crate::runtime`]; this module only says what the environment holds.

use forgejo_core::config::{Env, HostKey, Presence, SystemEnv};
use forgejo_core::context::JobCheckout;

/// The real environment. What every part of fjo reads.
pub static PROCESS: SystemEnv = SystemEnv;

/// Where a command looks for the user's own programs: `GIT_EDITOR`, `PAGER`, `BROWSER` and the
/// others.
#[cfg(not(test))]
pub fn programs() -> &'static dyn Env {
    &PROCESS
}

/// None of them in a unit test, which would start the editor, the pager or the browser of whoever
/// runs the tests. One that means to run a program configures it.
#[cfg(test)]
pub fn programs() -> &'static dyn Env {
    struct Nothing;
    impl Env for Nothing {
        fn presence(&self, _: &str) -> forgejo_core::config::Presence {
            forgejo_core::config::Presence::Unset
        }
    }
    &Nothing
}

/// What the variables that name an instance or a repository hold: each may be an address with
/// credentials in it.
pub fn addresses(env: &dyn Env) -> impl Iterator<Item = String> {
    let named = [
        "FJO_HOST",
        "FORGEJO_HOST",
        "FJO_REPO",
        "FORGEJO_REPO",
        "FJ_FALLBACK_HOST",
        "FORGEJO_SERVER_URL",
    ];
    named.into_iter().filter_map(|name| env.get(name))
}

/// Whether this process is part of a Forgejo Actions job, by the variable the runner sets.
pub fn in_actions(env: &dyn Env) -> bool {
    env.get("FORGEJO_ACTIONS").as_deref() == Some("true")
}

/// Whether the environment's token is the one the runner made for this job.
///
/// The runner exports that one as `FORGEJO_TOKEN` and `GITHUB_TOKEN` alike, in every step; a
/// workflow that sets `FORGEJO_TOKEN` for a step leaves the two different. `FJO_TOKEN` is never
/// the runner's, and is the one used when both are set.
pub fn holds_the_jobs_own_token(env: &dyn Env) -> bool {
    in_actions(env)
        && env.get("FJO_TOKEN").is_none()
        && env.get("FORGEJO_TOKEN").is_some_and(|t| env.get("GITHUB_TOKEN") == Some(t))
}

/// The instance the Forgejo Actions job this process is part of runs on: `FORGEJO_SERVER_URL`,
/// which the runner sets, and only when `FORGEJO_ACTIONS=true`. Outside Actions the name is too
/// generic to trust on a developer machine.
pub fn actions_server(env: &dyn Env) -> Option<String> {
    in_actions(env)
        .then(|| env.get("FORGEJO_SERVER_URL"))
        .flatten()
        .and_then(|url| usable_host("FORGEJO_SERVER_URL", url))
}

/// What the Forgejo Actions job this process is part of runs for: `FORGEJO_REPOSITORY` (or
/// `GITHUB_REPOSITORY`, the runner sets both) on [`actions_server`].
pub fn job_checkout(env: &dyn Env) -> Option<JobCheckout> {
    let server = HostKey::parse(&actions_server(env)?).ok()?;
    let repo = env.get("FORGEJO_REPOSITORY").or_else(|| env.get("GITHUB_REPOSITORY"))?;
    Some(JobCheckout { server, repo: repo.parse().ok()? })
}

/// The instances to try, in order, when the flags, `FJO_HOST`/`FORGEJO_HOST`, the checkout's
/// remote and `hosts.toml` all named none: `FJ_FALLBACK_HOST` (what the `fj` client reads for the
/// same purpose), then [`actions_server`].
pub fn fallback_hosts(env: &dyn Env) -> Vec<String> {
    let fallback =
        env.get("FJ_FALLBACK_HOST").and_then(|given| usable_host("FJ_FALLBACK_HOST", given));
    fallback.into_iter().chain(actions_server(env)).collect()
}

/// `given`, or a warning (once per process and variable) and nothing when it names no host: a
/// typo in a last resort must not hide the next one, and must not pass unnoticed either.
fn usable_host(var: &'static str, given: String) -> Option<String> {
    use std::sync::Mutex;
    static WARNED: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
    match forgejo_core::config::HostKey::parse(&given) {
        Ok(_) => Some(given),
        Err(e) => {
            let first = WARNED.lock().is_ok_and(|mut warned| {
                let new = !warned.contains(&var);
                if new {
                    warned.push(var);
                }
                new
            });
            // `fjo doctor` reports it, and a completion says nothing.
            if first && !crate::session::inspecting() {
                let why = forgejo_core::error::render::headline(e.kind());
                let ignored = forgejo_core::error::usage(format!("ignoring {var}: {why}"));
                crate::exit::warn(&ignored, crate::exit::color());
            }
            None
        }
    }
}

/// One value from the real environment. **An empty variable counts as unset.**
pub fn var(key: &str) -> Option<String> {
    PROCESS.get(key)
}

/// An on/off switch from the real environment: on when the variable is set to anything but `0`,
/// **including the empty string**.
///
/// The one rule for every switch fjo reads (`FJO_PROMPT_DISABLED`, `FJO_NO_COMPAT_NOTES`,
/// `FJO_CONTAINER`). Empty counts as on because someone who exported a switch meant to set it,
/// and each switch's failure mode — a hung prompt, an upgrade that clobbers an image — makes "on"
/// the safe reading; `0` is the one way to say off.
pub fn switch(key: &str) -> bool {
    switch_in(&PROCESS, key)
}

pub fn switch_in(env: &dyn Env, key: &str) -> bool {
    match env.presence(key) {
        Presence::Unset => false,
        Presence::Empty => true,
        Presence::Value(v) => v != "0",
        // Set, to something that is certainly not `0`.
        Presence::NotUnicode(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use forgejo_core::config::MapEnv;

    #[test]
    fn a_switch_is_on_when_set_to_anything_but_zero_even_empty() {
        let on = |env: MapEnv| switch_in(&env, "FJO_X");
        assert!(on(MapEnv::new().with("FJO_X", "")));
        assert!(on(MapEnv::new().with("FJO_X", "1")));
        assert!(!on(MapEnv::new().with("FJO_X", "0")));
        assert!(!on(MapEnv::new()));
    }

    #[test]
    fn the_fallbacks_are_fjs_then_the_actions_server() {
        let actions = MapEnv::new()
            .with("FORGEJO_ACTIONS", "true")
            .with("FORGEJO_SERVER_URL", "https://ci.example");
        assert_eq!(fallback_hosts(&actions), ["https://ci.example"]);

        let both = actions.with("FJ_FALLBACK_HOST", "https://i.example");
        assert_eq!(fallback_hosts(&both), ["https://i.example", "https://ci.example"]);

        // Bug this prevents: a typo in FJ_FALLBACK_HOST ending the search, so a job that would
        // have worked with the variable unset says no host is set up.
        let typo = both.with("FJ_FALLBACK_HOST", "https://");
        assert_eq!(fallback_hosts(&typo), ["https://ci.example"]);

        // Outside Actions the name is too generic to trust.
        let laptop = MapEnv::new().with("FORGEJO_SERVER_URL", "https://ci.example");
        assert!(fallback_hosts(&laptop).is_empty());
    }
}
