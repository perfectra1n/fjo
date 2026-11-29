//! Which forge this build of the generator is for, as text.
//!
//! One source tree is compiled twice: as `xtask` (`cargo xtask`, tooling `fjo` and Forgejo)
//! and as `xtask-gea` (`cargo xtask-gea`, tooling `gea` and Gitea). Most of what differs
//! between the two builds is a *name* in something a developer reads or in a path the
//! generator writes to, and this module is the single place those names are spelled.
//!
//! It mirrors `forge_core::identity` and is deliberately a copy rather than a dependency:
//! `xtask` is not in the same dependency graph as the crates it tools (see the crate docs).
//!
//! Two forms, for the two places a name is needed. The **macros** expand to a string literal,
//! which is what `concat!`, attributes and `const` items need. The **constants** hold the same
//! values, for a format string that also captures a local (`format!("{TOOL} raw {group}")`).
//!
//! | | Forgejo build | Gitea build |
//! |---|---|---|
//! | `tool!()`, [`TOOL`] | `fjo` | `gea` |
//! | `tool_upper!()`, [`TOOL_UPPER`] | `FJO` | `GEA` |
//! | `forge!()`, [`FORGE`] | `Forgejo` | `Gitea` |
//! | `forge_lower!()`, [`FORGE_LOWER`] | `forgejo` | `gitea` |
//! | `xtask!()`, [`XTASK`] | `cargo xtask` | `cargo xtask-gea` |
//! | `xtask_src!()`, [`XTASK_SRC`] | `crates/xtask/src` | `crates/xtask/src` |
//!
//! Anything that differs by more than a name — an upstream URL, a lowering rule, the verified
//! spec counts — is `#[cfg(feature = "forgejo")]` / `#[cfg(feature = "gitea")]` at the place it
//! differs, not a value here. The per-forge `overrides.toml` and `stats.rs` (the verified spec
//! counts) live in `forgejo/` and `gitea/` next to this file.

#[cfg(feature = "forgejo")]
#[macro_use]
mod names {
    /// The command-line tool this generator builds: `"fjo"` or `"gea"`.
    macro_rules! tool {
        () => {
            "fjo"
        };
    }

    /// The tool's name in upper case, as environment variables spell it: `"FJO"` or `"GEA"`.
    macro_rules! tool_upper {
        () => {
            "FJO"
        };
    }

    /// The forge's name as prose spells it: `"Forgejo"` or `"Gitea"`.
    macro_rules! forge {
        () => {
            "Forgejo"
        };
    }

    /// The forge's name in lower case, as paths and crate names spell it: `"forgejo"` or
    /// `"gitea"`.
    macro_rules! forge_lower {
        () => {
            "forgejo"
        };
    }

    /// How this generator is invoked: `"cargo xtask"` or `"cargo xtask-gea"` (the aliases in
    /// `.cargo/config.toml`).
    macro_rules! xtask {
        () => {
            "cargo xtask"
        };
    }
}

#[cfg(feature = "gitea")]
#[macro_use]
mod names {
    /// The command-line tool this generator builds: `"fjo"` or `"gea"`.
    macro_rules! tool {
        () => {
            "gea"
        };
    }

    /// The tool's name in upper case, as environment variables spell it: `"FJO"` or `"GEA"`.
    macro_rules! tool_upper {
        () => {
            "GEA"
        };
    }

    /// The forge's name as prose spells it: `"Forgejo"` or `"Gitea"`.
    macro_rules! forge {
        () => {
            "Gitea"
        };
    }

    /// The forge's name in lower case, as paths and crate names spell it: `"forgejo"` or
    /// `"gitea"`.
    macro_rules! forge_lower {
        () => {
            "gitea"
        };
    }

    /// How this generator is invoked: `"cargo xtask"` or `"cargo xtask-gea"` (the aliases in
    /// `.cargo/config.toml`).
    macro_rules! xtask {
        () => {
            "cargo xtask-gea"
        };
    }
}

/// This generator's own source directory, workspace-relative, for messages that send a
/// developer to a file in it.
macro_rules! xtask_src {
    () => {
        "crates/xtask/src"
    };
}

/// The command-line tool this generator builds: `fjo` or `gea`.
pub const TOOL: &str = tool!();
/// The tool's name in upper case, as environment variables spell it: `FJO` or `GEA`.
pub const TOOL_UPPER: &str = tool_upper!();
/// The forge's name as prose spells it: `Forgejo` or `Gitea`.
pub const FORGE: &str = forge!();
/// The forge's name in lower case, as paths and crate names spell it: `forgejo` or `gitea`.
pub const FORGE_LOWER: &str = forge_lower!();
/// How this generator is invoked: `cargo xtask` or `cargo xtask-gea`.
pub const XTASK: &str = xtask!();
/// This generator's own source directory, workspace-relative.
pub const XTASK_SRC: &str = xtask_src!();
/// The per-forge overrides file, workspace-relative.
pub const OVERRIDES_PATH: &str = concat!(xtask_src!(), "/", forge_lower!(), "/overrides.toml");
/// The per-forge verified spec counts (`stats::EXPECTED`), workspace-relative.
pub const STATS_PATH: &str = concat!(xtask_src!(), "/", forge_lower!(), "/stats.rs");

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a build that is half one forge and half the other. The feature picks
    /// the forge, and every name has to follow it.
    #[test]
    fn the_names_belong_to_the_forge_this_build_is_for() {
        let want = if cfg!(feature = "forgejo") {
            ("fjo", "Forgejo", "cargo xtask")
        } else {
            ("gea", "Gitea", "cargo xtask-gea")
        };
        assert_eq!((TOOL, FORGE, XTASK), want);
        assert_eq!(TOOL_UPPER, TOOL.to_uppercase());
        assert_eq!(FORGE_LOWER, FORGE.to_lowercase());
    }

    /// Bug this prevents: a message that sends a developer to a file that is not there. The
    /// paths are spelled by hand, so they are checked against the tree this was built from.
    #[test]
    fn the_paths_in_messages_exist() {
        let root = crate::workspace_root();
        assert!(root.join(XTASK_SRC).join("main.rs").is_file(), "{XTASK_SRC}");
        assert!(root.join(OVERRIDES_PATH).is_file(), "{OVERRIDES_PATH}");
        assert!(root.join(STATS_PATH).is_file(), "{STATS_PATH}");
    }
}
