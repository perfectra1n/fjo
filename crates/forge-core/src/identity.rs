//! Which forge this build is for, as text.
//!
//! One source tree is compiled twice: once into `forgejo-core` (for `fjo`, the Forgejo CLI)
//! and once into `gitea-core` (for `gea`, the Gitea CLI). The two builds are the same program
//! over two servers, and almost every difference between them is a *name* in something a
//! user reads: `fjo auth login` or `gea auth login`, `FJO_TOKEN` or `GEA_TOKEN`, "no Forgejo
//! host configured" or "no Gitea host configured". This module is the single place those
//! names are spelled, so the code that prints them is written once.
//!
//! Two forms, for the two places a name is needed:
//!
//! * **Macros** that expand to a string *literal*: [`tool!`](crate::tool),
//!   [`tool_upper!`](crate::tool_upper), [`forge!`](crate::forge),
//!   [`forge_lower!`](crate::forge_lower), [`forge_upper!`](crate::forge_upper). A literal is
//!   what `concat!`, attributes and `const` items need, and it costs nothing at run time:
//!
//!   ```
//!   # #[cfg(feature = "forgejo")] use forgejo_core as forge_core;
//!   # #[cfg(feature = "gitea")] use gitea_core as forge_core;
//!   const LOGIN: &str = concat!(forge_core::tool!(), " auth login");
//!   assert!(LOGIN.ends_with(" auth login"));
//!   ```
//!
//! * **Constants** with the same values: [`TOOL`], [`TOOL_UPPER`], [`FORGE`], [`FORGE_LOWER`],
//!   [`FORGE_UPPER`]. A format string can capture a constant by name, which `concat!` cannot
//!   do once the string also captures a local:
//!
//!   ```
//!   # #[cfg(feature = "forgejo")] use forgejo_core as forge_core;
//!   # #[cfg(feature = "gitea")] use gitea_core as forge_core;
//!   use forge_core::identity::TOOL;
//!   let host = "git.example.org";
//!   let hint = format!("{TOOL} auth login --host {host}");
//!   assert!(hint.ends_with(" auth login --host git.example.org"));
//!   ```
//!
//! | | Forgejo build | Gitea build |
//! |---|---|---|
//! | `tool!()`, [`TOOL`] | `fjo` | `gea` |
//! | `tool_upper!()`, [`TOOL_UPPER`] | `FJO` | `GEA` |
//! | `forge!()`, [`FORGE`] | `Forgejo` | `Gitea` |
//! | `forge_lower!()`, [`FORGE_LOWER`] | `forgejo` | `gitea` |
//! | `forge_upper!()`, [`FORGE_UPPER`] | `FORGEJO` | `GITEA` |
//!
//! The macros are defined by *this* crate's `forgejo`/`gitea` feature, not the caller's: a
//! crate that depends on `gitea-core` gets `"gea"` from `tool!()` whatever its own features
//! say. That is what makes the dependency (`forge_core = { package = "gitea-core", .. }`) the
//! one switch that decides which tool a crate is part of.
//!
//! Anything that differs between the forges by more than a name — an endpoint, a response
//! shape, a whole module — is `#[cfg(feature = "forgejo")]` / `#[cfg(feature = "gitea")]` at
//! the place it differs, not a value here.

#[cfg(feature = "forgejo")]
mod names {
    /// The command-line tool's name: `"fjo"` or `"gea"`.
    #[macro_export]
    macro_rules! tool {
        () => {
            "fjo"
        };
    }

    /// The tool's name in upper case, as environment variables spell it: `"FJO"` or `"GEA"`.
    #[macro_export]
    macro_rules! tool_upper {
        () => {
            "FJO"
        };
    }

    /// The forge's name as prose spells it: `"Forgejo"` or `"Gitea"`.
    #[macro_export]
    macro_rules! forge {
        () => {
            "Forgejo"
        };
    }

    /// The forge's name in lower case: `"forgejo"` or `"gitea"`.
    #[macro_export]
    macro_rules! forge_lower {
        () => {
            "forgejo"
        };
    }

    /// The forge's name in upper case, as environment variables spell it: `"FORGEJO"` or
    /// `"GITEA"`.
    #[macro_export]
    macro_rules! forge_upper {
        () => {
            "FORGEJO"
        };
    }
}

#[cfg(feature = "gitea")]
mod names {
    /// The command-line tool's name: `"fjo"` or `"gea"`.
    #[macro_export]
    macro_rules! tool {
        () => {
            "gea"
        };
    }

    /// The tool's name in upper case, as environment variables spell it: `"FJO"` or `"GEA"`.
    #[macro_export]
    macro_rules! tool_upper {
        () => {
            "GEA"
        };
    }

    /// The forge's name as prose spells it: `"Forgejo"` or `"Gitea"`.
    #[macro_export]
    macro_rules! forge {
        () => {
            "Gitea"
        };
    }

    /// The forge's name in lower case: `"forgejo"` or `"gitea"`.
    #[macro_export]
    macro_rules! forge_lower {
        () => {
            "gitea"
        };
    }

    /// The forge's name in upper case, as environment variables spell it: `"FORGEJO"` or
    /// `"GITEA"`.
    #[macro_export]
    macro_rules! forge_upper {
        () => {
            "GITEA"
        };
    }
}

/// The command-line tool's name: `fjo` or `gea`.
pub const TOOL: &str = crate::tool!();
/// The tool's name in upper case, as environment variables spell it: `FJO` or `GEA`.
pub const TOOL_UPPER: &str = crate::tool_upper!();
/// The forge's name as prose spells it: `Forgejo` or `Gitea`.
pub const FORGE: &str = crate::forge!();
/// The forge's name in lower case: `forgejo` or `gitea`.
pub const FORGE_LOWER: &str = crate::forge_lower!();
/// The forge's name in upper case, as environment variables spell it: `FORGEJO` or `GITEA`.
pub const FORGE_UPPER: &str = crate::forge_upper!();

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: the two spellings of one name drifting apart, so that a message
    /// built with `tool!()` and one built with `{TOOL}` name different programs.
    #[test]
    fn every_constant_is_its_macro() {
        assert_eq!(TOOL, crate::tool!());
        assert_eq!(TOOL_UPPER, crate::tool_upper!());
        assert_eq!(FORGE, crate::forge!());
        assert_eq!(FORGE_LOWER, crate::forge_lower!());
        assert_eq!(FORGE_UPPER, crate::forge_upper!());
    }

    /// Bug this prevents: a case variant edited on its own. Environment variables are built
    /// from the upper-case forms and config paths from the lower-case ones, so `FJO_TOKEN`
    /// and `~/.config/fjo` only stay about the same tool if these agree.
    #[test]
    fn the_case_variants_agree() {
        assert_eq!(TOOL_UPPER, TOOL.to_uppercase());
        assert_eq!(FORGE_LOWER, FORGE.to_lowercase());
        assert_eq!(FORGE_UPPER, FORGE.to_uppercase());
    }

    /// Bug this prevents: a build that is half one forge and half the other. The feature picks
    /// the forge, and every name has to follow it.
    #[test]
    fn the_names_belong_to_the_forge_this_build_is_for() {
        let want = if cfg!(feature = "forgejo") { ("fjo", "Forgejo") } else { ("gea", "Gitea") };
        assert_eq!((TOOL, FORGE), want);
    }
}
