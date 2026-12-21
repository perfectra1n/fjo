//! The process environment as fjo reads it, and the last-resort host it may name.
//!
//! The runner sets every variable of a Forgejo Actions job twice, as `FORGEJO_X` and, for
//! workflows written for GitHub, as `GITHUB_X`; fjo reads the Forgejo name only, since the other
//! never says anything more.
//!
//! `FJ_FALLBACK_HOST` and, inside Forgejo Actions, `FORGEJO_SERVER_URL` name an instance, but not
//! the way `FORGEJO_HOST` does: that one outranks the checkout and `hosts.toml`, and these two
//! must not. They are a last resort, read by [`fallback_host`] only when nothing else names a
//! host.

use forgejo_core::config::{Env, Presence, SystemEnv};

/// The real environment. What every part of fjo reads.
pub static PROCESS: SystemEnv = SystemEnv;

/// The instance to use when the flags, `FJO_HOST`/`FORGEJO_HOST`, the checkout's remote and
/// `hosts.toml` all named none: `FJ_FALLBACK_HOST` (what the `fj` client reads for the same
/// purpose), then — only inside Forgejo Actions (`FORGEJO_ACTIONS=true`) — `FORGEJO_SERVER_URL`,
/// which the runner sets to the instance the job runs on. With the job's `FORGEJO_TOKEN` that is
/// a complete configuration, so `fjo` works in a workflow step with no setup. Outside Actions
/// `FORGEJO_SERVER_URL` is ignored: it is too generic a name to trust on a developer machine.
pub fn fallback_host(env: &dyn Env) -> Option<String> {
    env.get("FJ_FALLBACK_HOST").or_else(|| {
        (env.get("FORGEJO_ACTIONS").as_deref() == Some("true"))
            .then(|| env.get("FORGEJO_SERVER_URL"))
            .flatten()
    })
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

fn switch_in(env: &dyn Env, key: &str) -> bool {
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
    fn the_fallback_host_is_fjs_then_the_actions_server() {
        let actions = MapEnv::new()
            .with("FORGEJO_ACTIONS", "true")
            .with("FORGEJO_SERVER_URL", "https://ci.example");
        assert_eq!(fallback_host(&actions).as_deref(), Some("https://ci.example"));

        let both = actions.with("FJ_FALLBACK_HOST", "https://i.example");
        assert_eq!(fallback_host(&both).as_deref(), Some("https://i.example"));

        // Outside Actions the name is too generic to trust.
        let laptop = MapEnv::new().with("FORGEJO_SERVER_URL", "https://ci.example");
        assert_eq!(fallback_host(&laptop), None);
    }
}
