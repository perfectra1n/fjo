//! `fjo completion` — a shell completion script, and the engine that script calls back into.
//!
//! # Two kinds of script
//!
//! The default script is a few lines that run `FJO_COMPLETE=<shell> fjo -- <words>` on every TAB
//! and offer what that prints ([`engine::answer`], checked first thing in `main`). Because fjo
//! answers, the answer can come from anywhere fjo can look: the whole command tree, `fjo raw`'s
//! operations and flags included (built for the one group on the line, see [`engine`]), the
//! hosts and aliases in the configuration, git's remotes and branches, and values from the
//! selected instance — issue numbers, labels, branches — through a runtime that only looks
//! ([`api`]). `fjo completion <shell> --static` prints the self-contained script clap generates
//! ahead of time instead: it never runs fjo, so it completes commands and flags only, and stops
//! at `fjo raw`'s group names, because the operations under them are what the two-phase parse
//! exists to avoid building and would make a bash script well over a megabyte.
//!
//! Every script ends with a marker comment, `# fjo <version> <kind> completion` ([`marker`]), so
//! `fjo doctor` can tell a script this version wrote from one an older version left behind.

pub mod api;
pub mod context;
pub mod engine;
pub mod sources;

use clap::builder::PossibleValue;
use clap::{Args as ClapArgs, Command, ValueEnum};
use forgejo_core::Result;

use crate::cmd::support;
use crate::cmd::support::Emit;
use crate::global::GlobalOpts;

/// The environment variable the scripts set when they call back into fjo. Not clap's default
/// `COMPLETE`, which every clap program shares.
pub const VAR: &str = "FJO_COMPLETE";

#[derive(Debug, ClapArgs)]
#[command(after_long_help = LONG_HELP)]
pub struct Args {
    /// Shell to generate a script for
    #[arg(value_name = "SHELL", value_enum)]
    pub shell: Shell,
    /// Print a self-contained script that never runs fjo while completing: no values from your
    /// configuration or instance, and no raw operations
    #[arg(long = "static")]
    pub static_script: bool,
}

const LONG_HELP: &str = "\
Generate a shell completion script.

The script runs fjo each time you press TAB, so commands, flags, `fjo raw`
operations and their flags complete, and so do values: hosts and aliases from
your configuration, git remotes and branches, and issue numbers, pull requests,
labels, milestones, branches and more from the selected instance. Instance
lookups use your saved login, take at most a second and a half, and change
nothing; turn them off with `fjo config set api_completion disabled` (add
--host for one instance).

--static prints a self-contained script that never runs fjo instead. It covers
commands, flags and `fjo raw` group names, and nothing from your configuration
or instance. Individual raw operations are not included in it. Find them with
`fjo raw search <words>` or `fjo raw <group> --help`.

  fjo completion bash > ~/.local/share/bash-completion/completions/fjo
  fjo completion zsh  > \"${fpath[1]}/_fjo\"
  fjo completion fish > ~/.config/fish/completions/fjo.fish
  fjo completion bash --static > /etc/bash_completion.d/fjo";

/// The shells fjo writes scripts for.
///
/// Spelled out locally rather than re-exporting `clap_complete::Shell` so that the value list in
/// `--help` is ours and cannot silently grow or shrink with a dependency bump — a completion for a
/// shell we have never tested is not a feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
    PowerShell,
    Elvish,
}

impl ValueEnum for Shell {
    fn value_variants<'a>() -> &'a [Self] {
        &[Self::Bash, Self::Zsh, Self::Fish, Self::PowerShell, Self::Elvish]
    }

    fn to_possible_value(&self) -> Option<PossibleValue> {
        Some(PossibleValue::new(self.as_str()))
    }
}

impl Shell {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Zsh => "zsh",
            Self::Fish => "fish",
            Self::PowerShell => "powershell",
            Self::Elvish => "elvish",
        }
    }

    /// The shell a script names in [`VAR`]: one of ours, or a path to it (`$SHELL`), or `pwsh`.
    pub fn from_name(name: &str) -> Option<Self> {
        let stem = std::path::Path::new(name).file_stem()?.to_str()?;
        match stem {
            "bash" => Some(Self::Bash),
            "zsh" => Some(Self::Zsh),
            "fish" => Some(Self::Fish),
            "powershell" | "pwsh" | "powershell_ise" => Some(Self::PowerShell),
            "elvish" => Some(Self::Elvish),
            _ => None,
        }
    }

    /// clap's adapter for the shell, which writes the registration script.
    fn env_completer(self) -> &'static dyn clap_complete::env::EnvCompleter {
        match self {
            Self::Bash => &clap_complete::env::Bash,
            Self::Zsh => &clap_complete::env::Zsh,
            Self::Fish => &clap_complete::env::Fish,
            Self::PowerShell => &clap_complete::env::Powershell,
            Self::Elvish => &clap_complete::env::Elvish,
        }
    }
}

impl From<Shell> for clap_complete::Shell {
    fn from(s: Shell) -> Self {
        match s {
            Shell::Bash => Self::Bash,
            Shell::Zsh => Self::Zsh,
            Shell::Fish => Self::Fish,
            Shell::PowerShell => Self::PowerShell,
            Shell::Elvish => Self::Elvish,
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    support::no_document(globals, "a completion script is shell code, not a JSON document")?;
    let (shell, static_script) = (args.shell, args.static_script);
    Emit::plain(globals).render_text(|out| match static_script {
        true => write_static(shell, out),
        false => write_dynamic(shell, out),
    })
}

/// The script that calls back into `fjo` by name (found on `PATH`, so a script generated once
/// and shipped in a release archive works wherever fjo is installed), ending with [`marker`].
pub fn write_dynamic(shell: Shell, out: &mut dyn std::io::Write) -> std::io::Result<()> {
    match shell {
        Shell::Bash => out.write_all(BASH.replace("VAR", VAR).as_bytes())?,
        Shell::Zsh | Shell::Fish | Shell::PowerShell | Shell::Elvish => {
            shell.env_completer().write_registration(VAR, "fjo", "fjo", "fjo", out)?;
        }
    }
    if shell == Shell::Zsh {
        // Installed as `_fjo` on `fpath`, the file is autoloaded as the function `_fjo` on the
        // first TAB, and running it only defines and registers the completer: without this the
        // first TAB of every shell would complete nothing. Sourced instead, `funcstack[1]` is not
        // `_fjo` and nothing runs.
        writeln!(out, "{ZSH_AUTOLOAD}")?;
    }
    writeln!(out, "{}", marker(Kind::Dynamic))
}

/// The bash script. Its own rather than clap's, for two reasons. bash splits `COMP_WORDS` at
/// `COMP_WORDBREAKS` (`:`, `=`, `@`), so `-R h:3000/o/r` would reach fjo as four words: the line
/// itself, the cursor and the break characters go along, and the engine reads the words from them
/// (`engine::BashLine`). And clap's hands the answer to `COMPREPLY` unquoted, where bash takes a
/// `*` in a name a server sent for a pattern and puts files of this directory in its place.
const BASH: &str = r#"_fjo_complete() {
    local ifs=$'\013' space=true found
    if compopt +o nospace 2> /dev/null; then
        space=false
    fi
    found=$( \
        _CLAP_IFS="$ifs" \
        _CLAP_COMPLETE_INDEX="$COMP_CWORD" \
        _FJO_COMP_LINE="$COMP_LINE" \
        _FJO_COMP_POINT="$COMP_POINT" \
        _FJO_COMP_WORDBREAKS="$COMP_WORDBREAKS" \
        VAR=bash \
        fjo -- "${COMP_WORDS[@]}" 2> /dev/null \
    )
    COMPREPLY=()
    while [[ -n "$found" ]]; do
        COMPREPLY+=("${found%%"$ifs"*}")
        [[ "$found" == *"$ifs"* ]] || break
        found="${found#*"$ifs"}"
    done
    if [[ $space == false && "${COMPREPLY-}" =~ [=/:]$ ]]; then
        compopt -o nospace
    fi
}
if [[ "${BASH_VERSINFO[0]}" -eq 4 && "${BASH_VERSINFO[1]}" -ge 4 || "${BASH_VERSINFO[0]}" -gt 4 ]]; then
    complete -o nospace -o bashdefault -o nosort -F _fjo_complete fjo
else
    complete -o nospace -o bashdefault -F _fjo_complete fjo
fi
"#;

/// The zsh script's last line of code: complete at once when the file runs as the autoloaded
/// `_fjo`. The function name is the one clap's zsh registration defines for `fjo`.
const ZSH_AUTOLOAD: &str =
    r#"if [ "$funcstack[1]" = "_fjo" ]; then _clap_dynamic_completer_fjo "$@"; fi"#;

/// clap's self-contained script over [`root`], ending with [`marker`].
fn write_static(shell: Shell, out: &mut dyn std::io::Write) -> std::io::Result<()> {
    let mut cmd = root();
    clap_complete::generate(clap_complete::Shell::from(shell), &mut cmd, "fjo", out);
    writeln!(out, "{}", marker(Kind::Static))
}

/// Which kind of script `fjo completion` wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A script that calls back into `fjo` on each TAB.
    Dynamic,
    /// A self-contained script (`--static`).
    Static,
}

impl Kind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Dynamic => "dynamic",
            Self::Static => "static",
        }
    }
}

/// The comment every script ends with, `# fjo <version> <kind> completion`: how `fjo doctor`
/// tells a script this version wrote from one an older version left behind. `#` starts a
/// comment in every shell fjo writes for.
pub fn marker(kind: Kind) -> String {
    format!("# fjo {} {} completion", env!("CARGO_PKG_VERSION"), kind.as_str())
}

/// Whether `script` was written by this version of fjo: its last non-empty line is a marker of
/// either kind.
pub fn is_current(script: &str) -> bool {
    let last = last_line(script);
    last.is_some_and(|l| l == marker(Kind::Dynamic) || l == marker(Kind::Static))
}

/// Which kind of script `script` is, by its marker, whichever version wrote it: so a `--static`
/// script is regenerated as one. A script with no marker was written by a fjo from before
/// markers, which wrote only self-contained scripts, so it is a static one too.
///
/// This holds for upgrades *from* this version on. An older fjo running `fjo upgrade` to this
/// one regenerates with its own command line, `fjo completion <shell>`, which now prints the
/// dynamic script: that one upgrade moves a script to the dynamic kind, and
/// `fjo completion <shell> --static` puts the static one back.
pub fn kind_of(script: &str) -> Kind {
    let last = last_line(script).unwrap_or_default();
    match last.split_whitespace().collect::<Vec<_>>().as_slice() {
        ["#", "fjo", _, "dynamic", "completion"] => Kind::Dynamic,
        _ => Kind::Static,
    }
}

/// The arguments that regenerate a script of `kind` for `shell`: `completion <shell>`, with
/// `--static` for a static one.
pub fn regenerate_args(shell: &str, kind: Kind) -> Vec<&str> {
    let mut args = vec!["completion", shell];
    if kind == Kind::Static {
        args.push("--static");
    }
    args
}

/// An installed completion script's text, whatever it was saved as: UTF-8 (a BOM dropped), or
/// UTF-16 when it starts with one's BOM — which is what PowerShell 5.1's `>` writes. `None` when
/// it cannot be read or decoded.
pub fn read_script(path: &std::path::Path) -> Option<String> {
    decode(&std::fs::read(path).ok()?)
}

fn decode(bytes: &[u8]) -> Option<String> {
    let units = |rest: &[u8], unit: fn([u8; 2]) -> u16| -> Vec<u16> {
        rest.as_chunks::<2>().0.iter().map(|&pair| unit(pair)).collect()
    };
    match bytes {
        [0xFF, 0xFE, rest @ ..] => String::from_utf16(&units(rest, u16::from_le_bytes)).ok(),
        [0xFE, 0xFF, rest @ ..] => String::from_utf16(&units(rest, u16::from_be_bytes)).ok(),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8(rest.to_vec()).ok(),
        all => String::from_utf8(all.to_vec()).ok(),
    }
}

fn last_line(script: &str) -> Option<&str> {
    script.lines().rev().find(|l| !l.trim().is_empty()).map(str::trim)
}

/// The command tree completions are generated from, and the same tree `alias set` checks a new
/// alias against: the real root, [`crate::cli::command`], so no command can be missing from it
/// (`fjo web` was, while this was a hand-built copy).
///
/// The one change is under `raw`: the real root forwards everything after `raw` to the layer-2
/// parse, so for completion the group names are hung off it as stubs. The engine swaps in the
/// real subtree of the one group on the line ([`engine`]).
pub fn root() -> Command {
    crate::cli::command().mut_subcommand("raw", |raw| {
        // `x` is `raw`'s hidden alias, answered by the layer-2 peek rather than by clap.
        raw.alias("x")
            .args_conflicts_with_subcommands(true)
            .subcommands(raw_group_stubs().get_subcommands().cloned())
    })
}

/// `fjo raw <group>` with no leaves under it.
///
/// The group names come from the generated table, so they cannot drift from what `fjo raw` will
/// actually accept.
fn raw_group_stubs() -> Command {
    let mut raw = Command::new("raw")
        .visible_alias("x")
        .about("Call any Forgejo API operation directly")
        .subcommand(
            Command::new("search")
                .about("Find an operation by keyword")
                .arg(clap::Arg::new("terms").num_args(1..)),
        );
    for group in forgejo_client::meta::GROUPS {
        raw = raw.subcommand(Command::new(group.name).about(group.about));
    }
    raw
}

/// Every top-level word `fjo` itself answers to, read from the command tree, for `alias set`'s
/// check of a new alias's name. Worked out once per process, and only when asked; running an
/// alias reads `alias::COMMANDS` instead, which a test holds to this.
pub fn command_names() -> &'static [String] {
    static NAMES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    NAMES.get_or_init(|| {
        let root = root();
        let mut out = Vec::new();
        for sc in root.get_subcommands() {
            out.push(sc.get_name().to_owned());
            out.extend(sc.get_all_aliases().map(str::to_owned));
        }
        out.sort();
        out.dedup();
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(shell: Shell, dynamic: bool) -> String {
        let mut buf = Vec::new();
        match dynamic {
            true => write_dynamic(shell, &mut buf).unwrap(),
            false => write_static(shell, &mut buf).unwrap(),
        }
        String::from_utf8(buf).expect("scripts are UTF-8")
    }

    /// Bug this prevents: a hand-built copy of the tree drifting from the real one, so a
    /// command (it was `fjo web`) is neither completed nor protected from `alias set`.
    #[test]
    fn the_completion_root_carries_all_three_layers() {
        let names = command_names();
        for cmd in crate::cli::command().get_subcommands() {
            assert!(names.iter().any(|n| n == cmd.get_name()), "{} is missing", cmd.get_name());
        }
        assert!(names.contains(&"api".to_owned()), "{names:?}");
        assert!(names.contains(&"raw".to_owned()), "{names:?}");
        assert!(names.contains(&"x".to_owned()), "the hidden raw alias: {names:?}");
        for group in [
            "auth",
            "config",
            "alias",
            "completion",
            "doctor",
            "upgrade",
            "status",
            "pr",
            "issue",
            "repo",
        ] {
            assert!(names.contains(&group.to_owned()), "{group} missing from {names:?}");
        }
    }

    /// Every leaf of the real tree, at every depth, is a leaf of the completion root, so no
    /// command added later can be missing from completion.
    #[test]
    fn every_leaf_of_the_cli_is_reachable_in_the_completion_root() {
        fn leaves(cmd: &Command, path: &str, out: &mut Vec<String>) {
            for sub in cmd.get_subcommands().filter(|s| s.get_name() != "raw") {
                let p = format!("{path} {}", sub.get_name());
                if sub.has_subcommands() {
                    leaves(sub, &p, out);
                } else {
                    out.push(p);
                }
            }
        }
        let (mut real, mut completed) = (Vec::new(), Vec::new());
        leaves(&crate::cli::command(), "", &mut real);
        leaves(&root(), "", &mut completed);
        assert!(real.len() > 200, "{}", real.len());
        assert_eq!(real, completed);
    }

    /// Bug this prevents: building the layer-2 leaves into the root after all, which is the cost
    /// the two-phase parse exists to avoid.
    #[test]
    fn raw_carries_group_names_but_no_leaves() {
        let root = root();
        let raw = root.get_subcommands().find(|c| c.get_name() == "raw").expect("raw");
        let groups: Vec<&str> = raw.get_subcommands().map(Command::get_name).collect();
        assert!(groups.contains(&"repo"), "{groups:?}");
        assert!(groups.contains(&"search"), "{groups:?}");
        let repo = raw.get_subcommands().find(|c| c.get_name() == "repo").expect("raw repo");
        assert_eq!(repo.get_subcommands().count(), 0, "layer-2 leaves must not be built");
    }

    /// The default scripts call back into the bare `fjo` with fjo's own variable, never an
    /// absolute path (they are shipped in release archives), and end with the marker.
    #[test]
    fn registration_scripts_call_back_bare_fjo_with_the_fjo_var() {
        let mut seen = std::collections::BTreeSet::new();
        for shell in <Shell as ValueEnum>::value_variants() {
            let text = script(*shell, true);
            assert!(text.contains(VAR), "{shell:?}: {text}");
            let others = text.replace(VAR, "").replace("_CLAP_COMPLETE_", "");
            assert!(!others.contains("COMPLETE="), "clap's shared variable: {text}");
            assert!(!text.contains("/fjo"), "{shell:?} names a path: {text}");
            assert_eq!(text.lines().last(), Some(marker(Kind::Dynamic).as_str()), "{shell:?}");
            assert!(is_current(&text));
            assert!(seen.insert(text), "{shell:?}'s script is another shell's");
        }
        let zsh = script(Shell::Zsh, true);
        assert!(zsh.starts_with("#compdef fjo"));
        // Autoloaded from fpath, the first TAB completes too: the funcstack check calls the
        // completer the registration defines, after it is defined.
        let defined = zsh.find("function _clap_dynamic_completer_fjo()").expect("the completer");
        let called = zsh.find(ZSH_AUTOLOAD).expect("the autoload call");
        assert!(called > defined, "{zsh}");
        for other in [Shell::Bash, Shell::Fish, Shell::PowerShell, Shell::Elvish] {
            assert!(!script(other, true).contains("funcstack"), "{other:?}");
        }
        // The protocol the engine reads back: bash and zsh pass the cursor this way, and bash
        // the line itself, which its own words split at `:`, `=` and `@`.
        let bash = script(Shell::Bash, true);
        assert!(bash.contains("_CLAP_COMPLETE_INDEX"));
        assert!(bash.contains(r#"_FJO_COMP_LINE="$COMP_LINE""#), "{bash}");
        assert!(bash.contains(r#"_FJO_COMP_WORDBREAKS="$COMP_WORDBREAKS""#), "{bash}");
        assert!(script(Shell::Zsh, true).contains("_CLAP_COMPLETE_INDEX"));
    }

    /// `--static` keeps the ahead-of-time script, which mentions the groups, ends with its own
    /// marker, and says what it leaves out.
    #[test]
    fn static_flag_keeps_the_aot_script() {
        for shell in <Shell as ValueEnum>::value_variants() {
            let text = script(*shell, false);
            assert!(text.contains("auth"), "{shell:?} script has no auth");
            assert!(!text.contains(VAR), "{shell:?}");
            assert_eq!(text.lines().last(), Some(marker(Kind::Static).as_str()));
        }
        assert!(LONG_HELP.contains("Individual raw operations are not included"), "{LONG_HELP}");
        assert!(LONG_HELP.contains("fjo raw search"), "{LONG_HELP}");
    }

    #[test]
    fn a_script_from_another_version_is_not_current() {
        assert!(!is_current("complete -F _fjo fjo\n"));
        assert!(!is_current("x\n# fjo 0.0.1 dynamic completion\n"));
        assert!(is_current(&format!("x\n{}\n\n", marker(Kind::Static))));
    }

    /// Bug this prevents: a `--static` script someone chose replaced with the dynamic one by
    /// `fjo upgrade` or by the doctor's fix.
    #[test]
    fn a_scripts_kind_is_read_back_from_its_marker_whatever_version_wrote_it() {
        assert_eq!(kind_of(&script(Shell::Bash, false)), Kind::Static);
        assert_eq!(kind_of(&script(Shell::Bash, true)), Kind::Dynamic);
        assert_eq!(kind_of("x\n# fjo 0.0.1 static completion\n"), Kind::Static);
        assert_eq!(kind_of("x\n# fjo 0.0.1 dynamic completion\n"), Kind::Dynamic);
        // Written before markers, by a fjo that wrote only static scripts.
        assert_eq!(kind_of("complete -F _fjo fjo\n"), Kind::Static);
        assert_eq!(regenerate_args("zsh", Kind::Static), ["completion", "zsh", "--static"]);
        assert_eq!(regenerate_args("zsh", Kind::Dynamic), ["completion", "zsh"]);
    }

    /// Bug this prevents: a script PowerShell 5.1 saved (`>` writes UTF-16 with a BOM) read as
    /// unreadable, and so as stale for ever.
    #[test]
    fn a_script_saved_as_utf16_is_read() {
        let text = format!("x\n{}\n", marker(Kind::Dynamic));
        let mut le = vec![0xFF, 0xFE];
        le.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(decode(&le).as_deref(), Some(text.as_str()));
        let mut be = vec![0xFE, 0xFF];
        be.extend(text.encode_utf16().flat_map(u16::to_be_bytes));
        assert_eq!(decode(&be).as_deref(), Some(text.as_str()));
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend(text.as_bytes());
        assert_eq!(decode(&bom).as_deref(), Some(text.as_str()));
        assert!(decode(&[0xFF, 0xFE, 0x00, 0xD8]).is_none(), "a lone surrogate");
    }

    #[test]
    fn a_shell_is_named_as_the_scripts_and_shell_variable_name_it() {
        assert_eq!(Shell::from_name("bash"), Some(Shell::Bash));
        assert_eq!(Shell::from_name("/usr/bin/zsh"), Some(Shell::Zsh));
        assert_eq!(Shell::from_name("pwsh"), Some(Shell::PowerShell));
        assert_eq!(Shell::from_name("tcsh"), None);
    }
}
