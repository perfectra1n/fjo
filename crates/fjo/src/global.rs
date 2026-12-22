//! The global flags, defined once for both halves of the two-phase parse.
//!
//! `main` parses `argv` twice over, in two very different ways: `fjo raw …` gets a
//! hand-built [`clap::Command`] carrying only the named layer-2 subtree, and everything else
//! gets the derive tree. Both roots need the same `--host`, `--jq`, `--json`, … so those
//! arguments are built here with the builder API and read back with [`GlobalOpts::from_matches`]
//! rather than derived. A `#[derive(Args)]` struct would only serve the derive half, and the
//! flags would then have to be written a second time for the layer-2 root — which is exactly
//! how the two halves come to disagree about what `--limit` means.
//!
//! # Why [`args`] takes a set of names already in use
//!
//! Layer 2 exposes the whole API as flags, so its 310 distinct generated flag names include
//! `--repo` (a path parameter on ~200 operations), `--template` (a body field on
//! `repo create`), `--color` (a body field on `label create`), and `--limit` (a query
//! parameter). A global argument is propagated into every subcommand, and clap answers a
//! duplicate long name with a panic — a crash driven by table contents, on a command line a
//! user could reasonably type.
//!
//! So the layer-2 root asks [`taken`] what the subtree already claimed and passes it here. A
//! global whose long name is taken keeps its short (`-R`, `-t`) and loses the long; one with
//! neither is dropped. At that depth the leaf's own meaning is the more specific one anyway:
//! on `fjo raw repo get`, `--repo` naming the repository path parameter is what the user
//! meant, and `-R owner/name` still supplies context.

use std::collections::BTreeSet;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use clap::{Arg, ArgAction, ArgMatches, Command, value_parser};
use forgejo_core::config::ColorPref;
use forgejo_core::error::{Result, usage};
use forgejo_core::types::RepoRef;

use crate::args::Refusal;

pub use crate::cmd::policy::Effect;
pub use crate::session::Report;

pub use crate::output::Encoding;

// Argument ids are prefixed so they cannot collide with layer 2's (`path:`, `query:`,
// `body:`, `form:`, `fjo:`) whatever the generated tables contain.
pub const HOST: &str = "g:host";
pub const LOGIN: &str = "g:login";
pub const REPO: &str = "g:repo";
pub const JSON: &str = "g:json";
pub const JQ: &str = "g:jq";
pub const TEMPLATE: &str = "g:template";
pub const COLOR: &str = "g:color";
pub const SUDO: &str = "g:sudo";
pub const OTP: &str = "g:otp";
pub const DEBUG: &str = "g:debug";
pub const NO_RETRY: &str = "g:no-retry";
pub const MAX_RETRIES: &str = "g:max-retries";
pub const INSECURE_TLS: &str = "g:insecure-skip-tls-verify";
pub const PAGINATE: &str = "g:paginate";
pub const LIMIT: &str = "g:limit";
pub const OUTPUT: &str = "g:output";
pub const FORCE: &str = "g:force";
pub const DRY_RUN: &str = "g:dry-run";
pub const CSV: &str = "g:csv";
pub const PAGE: &str = "g:page";
pub const NO_INPUT: &str = "g:no-input";
pub const CWD: &str = "g:cwd";

/// `--name` for a global's id (`g:name`).
fn long_flag(id: &str) -> String {
    format!("--{}", id.strip_prefix("g:").unwrap_or(id))
}

/// The heading global flags are grouped under in `--help`.
const HEADING: &str = "Global options";

/// Everything every command shares, read out of whichever root parsed the command line.
#[derive(Debug, Default, Clone)]
pub struct GlobalOpts {
    pub host: Option<String>,
    pub login: Option<String>,
    pub repo: Option<RepoRef>,
    /// `Some("")` is a bare `--json`: list the fields and exit. See
    /// [`crate::output::project::resolve`].
    pub json: Option<String>,
    pub jq: Option<String>,
    pub template: Option<String>,
    pub color: Option<ColorPref>,
    pub sudo: Option<String>,
    pub otp: Option<String>,
    pub debug: bool,
    pub no_retry: bool,
    pub max_retries: Option<u32>,
    pub insecure_skip_tls_verify: bool,
    pub paginate: bool,
    pub limit: Option<usize>,
    pub output: Option<PathBuf>,
    pub force: bool,
    /// `--dry-run`. Read it through [`crate::session::dry_run`], which is where the log it
    /// fills lives; this is only the flag.
    pub dry_run: bool,
    /// `--csv` as typed. [`GlobalOpts::validate`] moves it into [`GlobalOpts::json`] and sets
    /// [`GlobalOpts::encoding`], so nothing downstream reads this.
    pub csv: Option<String>,
    /// How machine output is written once `--json`'s field selection has been applied.
    pub encoding: Encoding,
    /// `--page N`. Only list commands that opted in accept it; see `cmd::policy::PAGED`.
    pub page: Option<Page>,
    /// `--no-input`. Read it through `cmd::support::interact::prompting`, which folds in
    /// every other reason not to ask.
    pub no_input: bool,
    /// `--cwd DIR`: where to look for the git repository.
    pub cwd: Option<WorkDir>,
    /// How a dry run's report is written, decided once by [`GlobalOpts::validate`].
    pub report: Report,
    /// What the leaf does, recorded by [`GlobalOpts::validate`]; what a dry run turns off (a
    /// prompt, an editor) depends on it.
    pub effect: Effect,
}

/// `--page N`: a 1-based page number, parsed at the command line so `0` and `-1` never get
/// further than clap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Page(NonZeroU32);

impl Page {
    pub fn new(n: NonZeroU32) -> Self {
        Self(n)
    }

    /// The 1-based number the user typed.
    pub fn get(self) -> u32 {
        self.0.get()
    }

    /// How many whole pages of `per_page` items come before this one.
    pub fn items_before(self, per_page: usize) -> usize {
        usize::try_from(self.get() - 1).unwrap_or(usize::MAX).saturating_mul(per_page)
    }
}

impl FromStr for Page {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        s.parse::<NonZeroU32>().map(Self).map_err(|e| {
            Refusal::new(match e.kind() {
                std::num::IntErrorKind::PosOverflow => {
                    format!("{s} is too large for a page number; the largest is {}", u32::MAX)
                }
                _ => format!("{s:?} is not a page number; pages start at 1"),
            })
        })
    }
}

/// `--cwd DIR`: a directory that existed when the command line was parsed, held as an absolute
/// path, so joining a relative path onto it can only ever happen once to any effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkDir(PathBuf);

impl WorkDir {
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl FromStr for WorkDir {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        let path = PathBuf::from(s);
        if !path.is_dir() {
            return Err(Refusal::new(format!("{s} is not a directory")));
        }
        // `std::path::absolute`, and nothing more. Not `canonicalize`: on Windows it answers
        // with a `\\?\` verbatim path, which `git` and most programs given it as a working
        // directory mishandle, and it resolves symlinks the user may have chosen deliberately.
        // Nor a lexical `..` fold: through a symlink, `link/..` is the link target's parent, not
        // the directory holding the link, so folding it would name a different directory from
        // the one `is_dir` just checked. On Unix `absolute` keeps `..` for the operating system
        // to resolve, exactly as `is_dir` did; on Windows it normalises, as Windows itself does.
        // Absolute is all a working directory needs, for a relative path to be joined onto it
        // only once.
        std::path::absolute(&path).map(Self).map_err(|e| Refusal::new(format!("{s}: {e}")))
    }
}

impl GlobalOpts {
    /// Who the command acts as, for a command it suggests.
    pub fn identity(&self) -> forgejo_core::error::render::Identity {
        forgejo_core::error::render::Identity { login: self.login.clone(), sudo: self.sudo.clone() }
    }

    /// The globals a command line fjo runs on the user's behalf (a `--select` follow-up) takes
    /// over from this one: everything that decides who it is and how it talks to the server, and
    /// nothing that shapes this run's own output.
    ///
    /// The destructuring is exhaustive on purpose: a new global does not compile until it is
    /// placed on one side. `--host` is left to the caller, which knows the instance it actually
    /// resolved (with its scheme), not only what was typed.
    pub fn carried(&self) -> Vec<std::ffi::OsString> {
        let Self {
            // The caller passes the resolved instance instead.
            host: _,
            login,
            // A follow-up names its own repository.
            repo: _,
            // Machine output belongs to this run; `--select` refuses it anyway. `encoding` is
            // only `--csv`'s, folded in by `validate`, so it stays behind with it.
            json: _,
            jq: _,
            template: _,
            csv: _,
            encoding: _,
            output: _,
            force: _,
            // How much of this list to show.
            paginate: _,
            limit: _,
            page: _,
            // Refused with `--select`, and decided per command.
            dry_run: _,
            no_input: _,
            report: _,
            effect: _,
            // A one-time code is spent by the request it authenticated; replaying it would
            // fail, so a follow-up that needs one asks for it (or says it cannot) itself.
            otp: _,
            // How the follow-up's own view is coloured, like the list's.
            color,
            sudo,
            debug,
            no_retry,
            max_retries,
            insecure_skip_tls_verify,
            cwd,
        } = self;
        let mut flags = Vec::new();
        // `--flag=value`, so a value starting with `-` is not read as a flag.
        let mut value = |id: &str, v: std::ffi::OsString| {
            let mut flag = std::ffi::OsString::from(format!("{}=", long_flag(id)));
            flag.push(v);
            flags.push(flag);
        };
        if let Some(v) = login {
            value(LOGIN, v.into());
        }
        if let Some(v) = sudo {
            value(SUDO, v.into());
        }
        if let Some(v) = color {
            value(COLOR, v.as_str().into());
        }
        if let Some(v) = max_retries {
            value(MAX_RETRIES, v.to_string().into());
        }
        if let Some(v) = cwd {
            value(CWD, v.path().as_os_str().to_owned());
        }
        for (on, id) in
            [(*debug, DEBUG), (*no_retry, NO_RETRY), (*insecure_skip_tls_verify, INSECURE_TLS)]
        {
            if on {
                flags.push(long_flag(id).into());
            }
        }
        flags
    }

    /// Read the globals back out of matches.
    ///
    /// `try_get_*` throughout, never `get_*`: [`args`] may legitimately have dropped an
    /// argument because the layer-2 leaf claimed its name, and `get_one` on an id the command
    /// does not define is a panic.
    pub fn from_matches(m: &ArgMatches) -> Self {
        Self {
            host: one::<String>(m, HOST),
            login: one::<String>(m, LOGIN),
            repo: one::<RepoRef>(m, REPO),
            json: one::<String>(m, JSON),
            jq: one::<String>(m, JQ),
            template: one::<String>(m, TEMPLATE),
            // clap has already validated the value against the allowed list, so an
            // unparseable one here is impossible rather than merely unlikely.
            color: one::<String>(m, COLOR).and_then(|s| s.parse().ok()),
            sudo: one::<String>(m, SUDO),
            otp: one::<String>(m, OTP),
            debug: flag(m, DEBUG),
            no_retry: flag(m, NO_RETRY),
            max_retries: one::<u32>(m, MAX_RETRIES),
            insecure_skip_tls_verify: flag(m, INSECURE_TLS),
            paginate: flag(m, PAGINATE),
            limit: one::<u64>(m, LIMIT).map(|n| n as usize),
            output: one::<PathBuf>(m, OUTPUT),
            force: flag(m, FORCE),
            dry_run: flag(m, DRY_RUN),
            csv: one::<String>(m, CSV),
            encoding: Encoding::Json,
            page: one::<Page>(m, PAGE),
            no_input: flag(m, NO_INPUT),
            cwd: one::<WorkDir>(m, CWD),
            report: Report::Text,
            effect: Effect::default(),
        }
    }

    /// Read the globals from a chain of matches, outermost last, taking the first value found.
    ///
    /// clap propagates a global argument's *value* between levels, but the direction it does so
    /// is an implementation detail, and a global can legally appear at any depth — `fjo --jq .
    /// api user` and `fjo api user --jq .` must behave identically. Merging across the levels we
    /// descended is a two-line guarantee of that, rather than a bet on which level clap chose.
    pub fn from_chain(chain: &[&ArgMatches]) -> Self {
        let mut out = Self::default();
        for m in chain {
            out = out.or(Self::from_matches(m));
        }
        out
    }

    /// Fill in anything unset from `other`.
    #[must_use]
    fn or(self, other: Self) -> Self {
        Self {
            host: self.host.or(other.host),
            login: self.login.or(other.login),
            repo: self.repo.or(other.repo),
            json: self.json.or(other.json),
            jq: self.jq.or(other.jq),
            template: self.template.or(other.template),
            color: self.color.or(other.color),
            sudo: self.sudo.or(other.sudo),
            otp: self.otp.or(other.otp),
            debug: self.debug || other.debug,
            no_retry: self.no_retry || other.no_retry,
            max_retries: self.max_retries.or(other.max_retries),
            insecure_skip_tls_verify: self.insecure_skip_tls_verify
                || other.insecure_skip_tls_verify,
            paginate: self.paginate || other.paginate,
            limit: self.limit.or(other.limit),
            output: self.output.or(other.output),
            force: self.force || other.force,
            dry_run: self.dry_run || other.dry_run,
            csv: self.csv.or(other.csv),
            encoding: if self.encoding == Encoding::Csv { self.encoding } else { other.encoding },
            page: self.page.or(other.page),
            no_input: self.no_input || other.no_input,
            cwd: self.cwd.or(other.cwd),
            report: if self.report == Report::Text { other.report } else { self.report },
            effect: self.effect,
        }
    }

    /// Refuse the combinations that cannot mean anything, and settle `--csv` into the shared
    /// field selection. Called once, before any command runs, with what the leaf about to run
    /// does ([`Effect::of`]).
    ///
    /// Idempotent: `--csv` is consumed, so a second call finds nothing left to move.
    pub fn validate(&mut self, effect: Effect) -> Result<()> {
        self.effect = effect;
        if let Some(fields) = self.csv.take() {
            if self.json.is_some() || self.jq.is_some() || self.template.is_some() {
                return Err(usage(
                    "--csv cannot be combined with --json, --jq or --template; pick one output \
                     format",
                ));
            }
            if self.dry_run && effect == Effect::MayWrite {
                return Err(usage(
                    "--dry-run reports what it would send as text, or as JSON with --json; \
                     --csv cannot describe it",
                ));
            }
            self.json = Some(fields);
            self.encoding = Encoding::Csv;
        }
        if self.page.is_some() && self.paginate {
            return Err(usage(
                "--page fetches one page and --paginate fetches them all; use one of them",
            ));
        }
        if self.dry_run && effect == Effect::MayWrite && self.template.is_some() {
            return Err(usage(
                "--template cannot format a dry run's report; use --json or --jq to read it",
            ));
        }
        // Under a dry run of a leaf that may write, `--json` or `--jq` asks for the report as
        // JSON. A bare `--json` means only that — not "list the fields" — so it is consumed here,
        // once, and no command sees it: field discovery and `fjo api`'s refusal of a bare
        // `--json` never fire. A read-only leaf has no report to format; its `--json` keeps its
        // usual meaning. `--jq` goes the same way: it filters the report, and the command never
        // sees it.
        if self.dry_run
            && effect == Effect::MayWrite
            && self.report == Report::Text
            && (self.json.is_some() || self.jq.is_some())
        {
            // Stdout then carries the report and nothing else, so the command's own field
            // selection goes too, bare or not: its human output is sent to stderr.
            self.report = Report::Json { jq: self.jq.take() };
            self.json = None;
        }
        Ok(())
    }

    /// The flag that selected fields, as a message to the user should name it: `--csv` when the
    /// selection came from `--csv` (which [`GlobalOpts::validate`] moves into `json`).
    pub fn fields_flag(&self) -> &'static str {
        match self.encoding {
            Encoding::Csv => "--csv",
            Encoding::Json => "--json",
        }
    }

    /// The flag that asked for machine output, for a refusal to name: `--jq` or `--template` when
    /// given, else [`GlobalOpts::fields_flag`].
    pub fn machine_flag(&self) -> &'static str {
        if self.jq.is_some() {
            "--jq"
        } else if self.template.is_some() {
            "--template"
        } else {
            self.fields_flag()
        }
    }

    /// The `--json`/`--jq`/`--template` triad, for deciding whether a command should print its
    /// human table.
    pub fn wants_machine_output(&self) -> bool {
        self.json.is_some() || self.jq.is_some() || self.template.is_some()
    }
}

fn one<T>(m: &ArgMatches, id: &str) -> Option<T>
where
    T: std::any::Any + Clone + Send + Sync + 'static,
{
    m.try_get_one::<T>(id).ok().flatten().cloned()
}

fn flag(m: &ArgMatches, id: &str) -> bool {
    m.try_get_one::<bool>(id).ok().flatten().copied().unwrap_or(false)
}

/// Long and short names already claimed anywhere in `cmd`, in the shape [`args`] expects:
/// long names bare, short names with a leading `-` so a one-letter long cannot be mistaken
/// for a short.
pub fn taken(cmd: &Command) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    walk(cmd, &mut out);
    out
}

fn walk(cmd: &Command, out: &mut BTreeSet<String>) {
    for a in cmd.get_arguments() {
        if let Some(l) = a.get_long() {
            out.insert(l.to_owned());
        }
        if let Some(aliases) = a.get_all_aliases() {
            out.extend(aliases.into_iter().map(str::to_owned));
        }
        if let Some(s) = a.get_short() {
            out.insert(format!("-{s}"));
        }
    }
    for sc in cmd.get_subcommands() {
        walk(sc, out);
    }
}

/// Add every global flag to `cmd`, skipping names `taken` already claims.
pub fn augment(mut cmd: Command, taken: &BTreeSet<String>) -> Command {
    for arg in args(taken) {
        cmd = cmd.arg(arg);
    }
    cmd
}

/// The global arguments. `taken` is empty for the derive root; see the module comment for why
/// the layer-2 root passes a populated one.
pub fn args(taken: &BTreeSet<String>) -> Vec<Arg> {
    let mut out = Vec::new();
    let mut push = |arg: Option<Arg>| {
        if let Some(a) = arg {
            out.push(a.global(true).help_heading(HEADING));
        }
    };

    push(
        named(
            Arg::new(HOST)
                .value_name("HOST")
                .action(ArgAction::Set)
                .help("Forgejo server to use [env: FJO_HOST, FORGEJO_HOST]"),
            "host",
            None,
            taken,
        )
        // `gh` spells this `--hostname`; accepting it hidden costs nothing and saves a
        // "did you mean" round trip for anyone with `gh` in their fingers.
        .map(|a| if taken.contains("hostname") { a } else { a.alias("hostname") }),
    );

    push(named(
        Arg::new(LOGIN)
            .value_name("USER")
            .action(ArgAction::Set)
            .help("Account to use on the selected host [env: FJO_USER, FORGEJO_USER]"),
        "login",
        None,
        taken,
    ));

    push(named(
        Arg::new(REPO)
            .value_name("OWNER/NAME")
            .action(ArgAction::Set)
            .value_parser(crate::args::refusing::<RepoRef>)
            .help("Repository to act on: owner/name, host/owner/name, or a URL"),
        "repo",
        Some('R'),
        taken,
    ));

    push(named(
        Arg::new(JSON)
            .value_name("FIELDS")
            .action(ArgAction::Set)
            // Bare `--json` is field discovery, and it is deliberately success rather than a
            // usage error. See `docs/output.md`, divergence 2.
            .num_args(0..=1)
            .default_missing_value("")
            .help("Comma-separated fields to output as JSON; bare --json lists the fields"),
        "json",
        None,
        taken,
    ));

    push(named(
        Arg::new(JQ)
            .value_name("EXPR")
            .action(ArgAction::Set)
            .help("Filter JSON output with a jq expression"),
        "jq",
        Some('q'),
        taken,
    ));

    push(named(
        Arg::new(TEMPLATE)
            .value_name("TEMPLATE")
            .action(ArgAction::Set)
            .help("Format the JSON output with a Go template"),
        "template",
        Some('t'),
        taken,
    ));

    push(named(
        Arg::new(COLOR)
            .value_name("WHEN")
            .action(ArgAction::Set)
            .value_parser(ColorPref::VALUES.to_vec())
            .help("When to colourise output"),
        "color",
        None,
        taken,
    ));

    push(named(
        Arg::new(SUDO)
            .value_name("USER")
            .value_parser(crate::args::account_name)
            .action(ArgAction::Set)
            .help("Act as another user (admin only)"),
        "sudo",
        None,
        taken,
    ));

    push(named(
        Arg::new(OTP)
            .value_name("CODE")
            .action(ArgAction::Set)
            .help("Two-factor code, sent as X-FORGEJO-OTP"),
        "otp",
        None,
        taken,
    ));

    push(named(
        Arg::new(DEBUG)
            .action(ArgAction::SetTrue)
            .help("Print context and request details to stderr"),
        "debug",
        None,
        taken,
    ));

    push(named(
        Arg::new(NO_RETRY).action(ArgAction::SetTrue).help("Send each request exactly once"),
        "no-retry",
        None,
        taken,
    ));

    push(named(
        Arg::new(MAX_RETRIES)
            .value_name("N")
            .action(ArgAction::Set)
            .value_parser(value_parser!(u32).range(0..=20))
            .help("Retry a retryable failure at most N times"),
        "max-retries",
        None,
        taken,
    ));

    push(named(
        Arg::new(INSECURE_TLS)
            .action(ArgAction::SetTrue)
            .help("Do not verify the server's TLS certificate")
            .long_help(
                "Do not verify the Forgejo instance's TLS certificate, for this command only: its \
                 API and web routes, and git's clone, fetch and push of its repositories. \
                 A proxy with an https:// address is not verified either. \
                 Other hosts are still verified, and git follows no redirect unless your git \
                 configuration turns redirects on for a more specific URL. Not honoured by the \
                 git credential helper (which git runs, not fjo) or by `fjo upgrade`. Prefer trusting the \
                 instance's CA with its `ca_file` setting; see `fjo config --help`.",
            ),
        "insecure-skip-tls-verify",
        None,
        taken,
    ));

    push(named(
        Arg::new(PAGINATE).action(ArgAction::SetTrue).help("Follow pagination to the last page"),
        "paginate",
        None,
        taken,
    ));

    push(named(
        Arg::new(LIMIT)
            .value_name("N")
            .action(ArgAction::Set)
            .value_parser(value_parser!(u64).range(1..))
            .help("Stop after N items in total, across all pages"),
        "limit",
        Some('L'),
        taken,
    ));

    push(named(
        Arg::new(OUTPUT)
            .value_name("FILE")
            .action(ArgAction::Set)
            .value_parser(value_parser!(PathBuf))
            .value_hint(clap::builder::ValueHint::FilePath)
            .help("Write the response body to FILE instead of stdout"),
        "output",
        None,
        taken,
    ));

    push(named(
        Arg::new(FORCE)
            .action(ArgAction::SetTrue)
            .help("Allow writing binary output to a terminal"),
        "force",
        None,
        taken,
    ));

    push(named(
        Arg::new(DRY_RUN)
            .action(ArgAction::SetTrue)
            .help("Show the writes the command would make, and make none of them"),
        "dry-run",
        None,
        taken,
    ));

    push(named(
        Arg::new(CSV)
            .value_name("FIELDS")
            .action(ArgAction::Set)
            // Bare `--csv` lists the fields, exactly as bare `--json` does.
            .num_args(0..=1)
            .default_missing_value("")
            .help("Comma-separated fields to output as CSV; bare --csv lists the fields"),
        "csv",
        None,
        taken,
    ));

    push(named(
        Arg::new(PAGE)
            .value_name("N")
            .action(ArgAction::Set)
            .value_parser(value_parser!(Page))
            .help("Show page N of a list, --limit items per page"),
        "page",
        None,
        taken,
    ));

    push(named(
        Arg::new(NO_INPUT)
            .action(ArgAction::SetTrue)
            .help("Never prompt or open an editor; fail with what to pass instead"),
        "no-input",
        None,
        taken,
    ));

    push(named(
        Arg::new(CWD)
            .value_name("DIR")
            .action(ArgAction::Set)
            .value_parser(value_parser!(WorkDir))
            .value_hint(clap::builder::ValueHint::DirPath)
            .help("Run git in DIR: find the checkout there, and resolve checkout paths against it"),
        "cwd",
        None,
        taken,
    ));

    out
}

/// Attach whichever of `long`/`short` is still free, or drop the argument if neither is.
///
/// Dropping matters: an `Arg` with no long and no short is a *positional* to clap, which would
/// silently swallow the next word on the command line.
fn named(
    arg: Arg,
    long: &'static str,
    short: Option<char>,
    taken: &BTreeSet<String>,
) -> Option<Arg> {
    let long_free = !taken.contains(long);
    let short_free = short.is_some_and(|s| !taken.contains(&format!("-{s}")));
    if !long_free && !short_free {
        return None;
    }
    let mut arg = arg;
    if long_free {
        arg = arg.long(long);
    }
    if let (Some(s), true) = (short, short_free) {
        arg = arg.short(s);
    }
    Some(arg)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every global a follow-up carries is spelled as the root really spells it, and its value
    /// parses back to the same `GlobalOpts`.
    #[test]
    fn carried_globals_parse_back_to_themselves() {
        let globals = GlobalOpts {
            login: Some("ann".into()),
            sudo: Some("bob".into()),
            otp: Some("123456".into()),
            color: Some(ColorPref::Always),
            debug: true,
            no_retry: true,
            max_retries: Some(2),
            insecure_skip_tls_verify: true,
            cwd: "/tmp".parse().ok(),
            json: Some("name".into()),
            limit: Some(3),
            ..GlobalOpts::default()
        };
        let carried = globals.carried();
        let mut argv: Vec<std::ffi::OsString> = vec!["fjo".into()];
        argv.extend(carried.iter().cloned());
        let m = root(&BTreeSet::new()).try_get_matches_from(&argv).expect("carried globals parse");
        let back = GlobalOpts::from_chain(&[&m]);
        assert_eq!(back.login.as_deref(), Some("ann"));
        assert_eq!(back.sudo.as_deref(), Some("bob"));
        assert_eq!(back.otp, None, "a one-time code is not replayed");
        assert_eq!(back.color, Some(ColorPref::Always));
        assert!(back.debug && back.no_retry && back.insecure_skip_tls_verify);
        assert_eq!(back.max_retries, Some(2));
        assert_eq!(back.cwd.as_ref().map(WorkDir::path), Some(Path::new("/tmp")));
        assert!(back.json.is_none() && back.limit.is_none(), "output and window stay behind");
        assert!(GlobalOpts::default().carried().is_empty());
    }

    fn root(taken: &BTreeSet<String>) -> Command {
        augment(Command::new("fjo").no_binary_name(false), taken)
    }

    fn parse(words: &[&str]) -> GlobalOpts {
        let m = root(&BTreeSet::new())
            .try_get_matches_from(words)
            .unwrap_or_else(|e| panic!("{words:?}: {e}"));
        GlobalOpts::from_matches(&m)
    }

    #[test]
    fn bare_json_arrives_as_an_empty_string() {
        // Bug this prevents: wiring `--json` as a plain `Set` argument, which makes bare
        // `--json` a "requires a value" usage error and kills field discovery.
        assert_eq!(parse(&["fjo", "--json"]).json.as_deref(), Some(""));
        assert_eq!(parse(&["fjo", "--json", "a,b"]).json.as_deref(), Some("a,b"));
        assert_eq!(parse(&["fjo"]).json, None);
    }

    #[test]
    fn shorts_and_env_shaped_flags_round_trip() {
        let g = parse(&["fjo", "-R", "them/proj", "-q", ".[0]", "-t", "{{.}}", "--limit", "7"]);
        assert_eq!(g.repo.map(|r| r.to_string()).as_deref(), Some("them/proj"));
        assert_eq!(g.jq.as_deref(), Some(".[0]"));
        assert_eq!(g.template.as_deref(), Some("{{.}}"));
        assert_eq!(g.limit, Some(7));
    }

    #[test]
    fn the_foundation_flags_round_trip() {
        let dir = std::env::temp_dir();
        let dir = dir.to_string_lossy();
        let g =
            parse(&["fjo", "--dry-run", "--page", "3", "--no-input", "--cwd", &dir, "--csv", "a"]);
        assert!(g.dry_run && g.no_input);
        assert_eq!(g.page.map(Page::get), Some(3));
        let absolute = std::path::absolute(dir.as_ref()).unwrap();
        assert_eq!(g.cwd.as_ref().map(WorkDir::path), Some(absolute.as_path()), "made absolute");
        assert_eq!(g.csv.as_deref(), Some("a"));
        assert_eq!(parse(&["fjo", "--csv"]).csv.as_deref(), Some(""), "bare --csv lists fields");
    }

    /// Bug this prevents: `--page 0` or `--cwd /nonexistent` getting past the command line and
    /// failing somewhere deep inside a command, or not failing at all.
    #[test]
    fn a_bad_page_or_working_directory_is_refused_by_clap() {
        for words in [
            &["fjo", "--page", "0"][..],
            &["fjo", "--page", "x"],
            &["fjo", "--cwd", "/no/such/dir"],
        ] {
            let e = root(&BTreeSet::new()).try_get_matches_from(words).expect_err("refused");
            assert_eq!(e.kind(), clap::error::ErrorKind::ValueValidation, "{words:?}");
        }
    }

    #[test]
    fn csv_moves_into_the_shared_field_selection() {
        let mut g = parse(&["fjo", "--csv", "number,title"]);
        g.validate(Effect::MayWrite).unwrap();
        assert_eq!(g.json.as_deref(), Some("number,title"));
        assert_eq!(g.encoding, Encoding::Csv);
        g.validate(Effect::MayWrite).expect("validating twice is harmless");
        assert_eq!(g.encoding, Encoding::Csv);
    }

    #[test]
    fn combinations_that_mean_nothing_are_usage_errors() {
        for words in [
            &["fjo", "--csv", "a", "--json", "a"][..],
            &["fjo", "--csv", "a", "--jq", "."],
            &["fjo", "--csv", "a", "--dry-run"],
            &["fjo", "--page", "2", "--paginate"],
            &["fjo", "--dry-run", "--template", "{{.}}"],
        ] {
            let e = parse(words).validate(Effect::MayWrite).expect_err("refused");
            assert_eq!(e.exit_code(), 2, "{words:?}");
        }
    }

    /// Bug this prevents: `--dry-run --json` listing a command's fields, or `fjo api …
    /// --dry-run --json` refusing a bare `--json`, instead of printing the JSON report.
    #[test]
    fn a_bare_json_under_a_dry_run_asks_for_the_json_report() {
        let mut g = parse(&["fjo", "--dry-run", "--json"]);
        g.validate(Effect::MayWrite).unwrap();
        assert_eq!(g.report, Report::Json { jq: None });
        assert_eq!(g.json, None, "no command sees a bare --json to answer");

        let mut g = parse(&["fjo", "--dry-run", "--json", "number"]);
        g.validate(Effect::MayWrite).unwrap();
        // Stdout is the report's alone, so a field selection is taken from the command too.
        assert_eq!((g.report, g.json.as_deref()), (Report::Json { jq: None }, None));

        let mut g = parse(&["fjo", "--json"]);
        g.validate(Effect::MayWrite).unwrap();
        assert_eq!((g.report, g.json.as_deref()), (Report::Text, Some("")));
    }

    /// Bug this prevents: a write's `--jq` applied both to the dry-run report and, had the
    /// command printed anything, to its own output. Under a dry run of a write it is the
    /// report's alone; a read keeps it.
    #[test]
    fn jq_under_a_dry_run_belongs_to_the_report_of_a_write() {
        let mut g = parse(&["fjo", "--dry-run", "--jq", ".requests"]);
        g.validate(Effect::MayWrite).unwrap();
        assert_eq!(g.report, Report::Json { jq: Some(".requests".into()) });
        assert_eq!(g.jq, None, "taken from the command");
        g.validate(Effect::MayWrite).expect("validating twice is harmless");
        assert_eq!(g.report, Report::Json { jq: Some(".requests".into()) }, "and kept");

        let mut g = parse(&["fjo", "--dry-run", "--jq", ".[0]"]);
        g.validate(Effect::ReadOnly).unwrap();
        assert_eq!((g.report, g.jq.as_deref()), (Report::Text, Some(".[0]")));
    }

    /// Bug this prevents: `fjo pr view 1 --dry-run --json` printing the human view, because the
    /// bare `--json` was taken as a request for a report that a read never produces.
    #[test]
    fn a_read_only_leaf_keeps_its_json_under_a_dry_run() {
        for words in [&["fjo", "--dry-run", "--json"][..], &["fjo", "--dry-run", "--jq", "."]] {
            let mut g = parse(words);
            g.validate(Effect::ReadOnly).unwrap();
            assert_eq!(g.report, Report::Text, "{words:?}");
        }
        let mut g = parse(&["fjo", "--dry-run", "--json"]);
        g.validate(Effect::ReadOnly).unwrap();
        assert_eq!(g.json.as_deref(), Some(""), "field discovery still answers");
        // Nor is any other output format refused: a read has no report for it to conflict with.
        parse(&["fjo", "--dry-run", "--csv", "a"]).validate(Effect::ReadOnly).expect("--csv");
        parse(&["fjo", "--dry-run", "-t", "{{.}}"]).validate(Effect::ReadOnly).expect("-t");
    }

    #[test]
    fn a_working_directory_is_absolute_and_never_verbatim() {
        let dotted = Path::new(".").join("..");
        let here = WorkDir::from_str(&dotted.to_string_lossy()).expect("the parent of . exists");
        let shown = here.path().to_string_lossy().into_owned();
        assert!(here.path().is_absolute(), "{shown}");
        assert!(!shown.starts_with(r"\\?\"), "a verbatim path leaks: {shown}");
        let parent = std::env::current_dir().unwrap();
        let expected = parent.parent().unwrap_or(&parent);
        assert!(same_dir(here.path(), expected), "{shown} is not {}", expected.display());
    }

    fn same_dir(a: &Path, b: &Path) -> bool {
        std::fs::canonicalize(a).unwrap() == std::fs::canonicalize(b).unwrap()
    }

    /// Bug this prevents: `--cwd link/..` folded lexically to the directory holding `link`, a
    /// different directory from the one `is_dir` checked and the one the operating system would
    /// enter — the link target's parent.
    #[cfg(unix)]
    #[test]
    fn dot_dot_through_a_symlink_is_left_to_the_operating_system() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("real").join("inner");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(tmp.path().join("real").join("marker"), "").unwrap();
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&target, elsewhere.join("link")).unwrap();

        let arg = elsewhere.join("link").join("..");
        let dir = WorkDir::from_str(&arg.to_string_lossy()).expect("a directory");
        assert!(
            dir.path().join("marker").exists(),
            "{}: the target's parent",
            dir.path().display()
        );
        assert!(same_dir(dir.path(), &tmp.path().join("real")));
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_working_directory_keeps_its_drive_and_drops_the_dots() {
        let here = WorkDir::from_str(".").unwrap();
        let shown = here.path().to_string_lossy().into_owned();
        assert!(!shown.starts_with(r"\\?\"), "{shown}");
        assert!(shown.as_bytes().get(1) == Some(&b':'), "a drive-letter path: {shown}");
    }

    /// A refusal of machine output names the flag the user typed, not all four.
    #[test]
    fn the_machine_flag_is_the_one_given() {
        let mut csv = parse(&["fjo", "--csv", "a"]);
        csv.validate(Effect::MayWrite).unwrap();
        assert_eq!(csv.machine_flag(), "--csv");
        assert_eq!(parse(&["fjo", "--json", "a"]).machine_flag(), "--json");
        assert_eq!(parse(&["fjo", "--jq", "."]).machine_flag(), "--jq");
        assert_eq!(parse(&["fjo", "-t", "x"]).machine_flag(), "--template");
    }

    #[test]
    fn page_counts_the_items_before_it() {
        let page = |n| Page::from_str(n).unwrap();
        assert_eq!(page("1").items_before(30), 0);
        assert_eq!(page("3").items_before(30), 60);
        assert!(Page::from_str("0").is_err());
        // "pages start at 1" is no answer to a number that is simply too big.
        let e = Page::from_str("4294967296").unwrap_err().to_string();
        assert!(e.contains("too large") && !e.contains("start at 1"), "{e}");
    }

    /// Every spelling of a global flag that takes a value — long, alias, short — on the real
    /// command tree: what peeking and alias expansion must skip to find the command word.
    fn value_flags_of(cmd: &Command) -> BTreeSet<String> {
        // Built, so every argument's value count is settled rather than left to defaults.
        let mut cmd = cmd.clone();
        cmd.build();
        let mut out = BTreeSet::new();
        for arg in cmd.get_arguments().filter(|a| a.is_global_set()) {
            let takes_value = arg.get_num_args().is_some_and(|n| n.max_values() > 0);
            if !takes_value || !arg.get_action().takes_values() {
                continue;
            }
            out.extend(arg.get_long().map(|l| format!("--{l}")));
            out.extend(
                arg.get_all_aliases().unwrap_or_default().into_iter().map(|a| format!("--{a}")),
            );
            out.extend(arg.get_short().map(|c| format!("-{c}")));
        }
        out
    }

    /// Bug this prevents: `fjo --cwd DIR <alias>` and `fjo --cwd DIR raw …` mistaking DIR for
    /// the command word, because two hand-kept lists of value-taking flags had missed `--cwd` and
    /// `--page`. There is one list now, in `fjo-raw`, and it is held to the real globals here.
    #[test]
    fn the_shared_value_flag_list_is_exactly_the_value_taking_globals() {
        let derived = value_flags_of(&crate::cli::command());
        let listed: BTreeSet<String> =
            fjo_raw::GLOBAL_VALUE_FLAGS.iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(listed, derived, "update fjo_raw::GLOBAL_VALUE_FLAGS");
    }

    /// The no-value globals' long names, which every raw leaf reserves (see
    /// `fjo_raw::GLOBAL_SWITCH_LONGS`), held to the real globals.
    #[test]
    fn the_reserved_switch_list_is_exactly_the_no_value_globals() {
        let mut cmd = crate::cli::command();
        cmd.build();
        let derived: BTreeSet<String> = cmd
            .get_arguments()
            .filter(|a| a.is_global_set())
            .filter(|a| !a.get_action().takes_values())
            .filter_map(|a| a.get_long().map(str::to_owned))
            .collect();
        let listed: BTreeSet<String> =
            fjo_raw::GLOBAL_SWITCH_LONGS.iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(listed, derived, "update fjo_raw::GLOBAL_SWITCH_LONGS");
    }

    /// Bug this prevents: a generated parameter named like a global switch taking its long name,
    /// which removes the global from the whole raw tree. Every raw leaf has `--dry-run`.
    #[test]
    fn every_raw_leaf_exposes_dry_run() {
        let mut missing = Vec::new();
        for op in forgejo_client::meta::OPS {
            let mut root = crate::raw::root(Some(op.group), Some(op.command));
            root.build();
            let leaf = root
                .find_subcommand("raw")
                .and_then(|r| r.find_subcommand(op.group))
                .and_then(|g| g.find_subcommand(op.command));
            // The global's own argument, not a parameter that took its name.
            let has = leaf.is_some_and(|l| {
                l.get_arguments().any(|a| a.get_id() == DRY_RUN && a.get_long() == Some("dry-run"))
            });
            if !has {
                missing.push(format!("raw {} {}", op.group, op.command));
            }
        }
        assert!(missing.is_empty(), "no --dry-run on: {missing:?}");
    }

    #[test]
    fn hostname_is_accepted_as_a_hidden_alias_of_host() {
        assert_eq!(parse(&["fjo", "--hostname", "x.example"]).host.as_deref(), Some("x.example"));
    }

    /// Bug this prevents: clap panicking on a duplicate long name when a global is propagated
    /// into a layer-2 leaf that already owns that name — `--repo` on the ~200 operations with a
    /// `{repo}` path parameter. The global must lose its long and keep `-R`.
    #[test]
    fn a_taken_long_name_leaves_the_short_behind() {
        let taken: BTreeSet<String> = ["repo".to_owned(), "color".to_owned()].into_iter().collect();
        let args = args(&taken);
        let repo = args.iter().find(|a| a.get_id() == REPO).expect("-R must survive");
        assert_eq!(repo.get_long(), None);
        assert_eq!(repo.get_short(), Some('R'));
        // `--color` has no short, so there is nothing left to keep and it is dropped whole
        // rather than becoming a positional.
        assert!(args.iter().all(|a| a.get_id() != COLOR));
    }

    /// Bug this prevents: a hint naming the repository with a value that starts with `-`
    /// pasting as `-R` with no value and some other flag. `flag_value` prints `-R=-o/r`, and clap
    /// hands `-R`'s value back without the `=` exactly as it does `--repo=-o/r`'s, so the short
    /// name the hint prints stays; the long one, which a leaf with a `--repo` of its own lacks, is
    /// not needed.
    #[test]
    fn a_hints_dash_leading_repo_parses_back_as_given_short_or_long() {
        use crate::cmd::support::testing::{leaf_values, parse_back};
        use forgejo_core::error::render::command_with;
        for flag in ["-R", "--repo"] {
            for repo in ["o/r", "-o/r", "--o/r", "-o/-r", "--state/all"] {
                let line = command_with("issue list", &[], Some("h"), None).flag_value(flag, repo);
                let m = parse_back(&line.to_string()).unwrap_or_else(|e| panic!("{line}: {e}"));
                assert_eq!(leaf_values(&m, &[], REPO), [repo], "{line}");
            }
            // A value that is no repository at all still reaches `-R` whole, to be refused there
            // by name rather than read as a flag `-x`.
            let line = command_with("issue list", &[], None, None).flag_value(flag, "-x");
            assert_eq!(line.to_string(), format!("fjo issue list {flag}=-x"));
            let e = parse_back(&line.to_string()).expect_err("-x is not a repository");
            assert_eq!(e.kind(), clap::error::ErrorKind::ValueValidation, "{line}: {e}");
            assert!(e.to_string().contains("invalid value '-x'"), "{line}: {e}");
        }
    }

    /// Bug this prevents: `fjo api user --jq .login` silently ignoring `--jq` because the value
    /// landed on the subcommand's matches while the caller read the root's (or the reverse).
    #[test]
    fn a_global_is_seen_wherever_on_the_line_it_appears() {
        let root = augment(
            Command::new("fjo").subcommand(Command::new("api").arg(Arg::new("e").index(1))),
            &BTreeSet::new(),
        );
        for words in [
            &["fjo", "--jq", ".login", "api", "user"][..],
            &["fjo", "api", "user", "--jq", ".login"][..],
        ] {
            let m = root.clone().try_get_matches_from(words).unwrap_or_else(|e| panic!("{e}"));
            let sub = m.subcommand_matches("api").expect("api");
            let g = GlobalOpts::from_chain(&[sub, &m]);
            assert_eq!(g.jq.as_deref(), Some(".login"), "{words:?}");
        }
    }

    #[test]
    fn taken_reports_longs_shorts_and_aliases() {
        let cmd = Command::new("x").subcommand(
            Command::new("leaf").arg(Arg::new("a").long("owner").short('o').alias("who")),
        );
        let t = taken(&cmd);
        assert!(t.contains("owner"));
        assert!(t.contains("who"));
        assert!(t.contains("-o"));
    }
}
