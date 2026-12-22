//! A value refused at the clap boundary, in `fjo`'s own words.
//!
//! clap reports a value its parser rejects as `error: invalid value 'x' for '<ARG>': …`, in its own
//! layout and outside `FJO_ERROR_FORMAT`. A parser that returns a [`Refusal`] is reported as the
//! usage error it would have been had the command parsed the string itself, so moving a value's
//! parsing into its type changes when it is refused, never how the refusal reads. A value one of
//! clap's own parsers refuses (a number, a path, a boolean, one of a closed set) is reworded as a
//! refusal too, by [`Refusal::of_clap`], naming the argument and what it takes.

use std::borrow::Cow;
use std::fmt;
use std::num::{IntErrorKind, ParseFloatError, ParseIntError};
use std::str::FromStr;

use clap::error::{ContextKind, ContextValue, ErrorKind as ClapKind};

use forgejo_core::error::usage;
use forgejo_core::http::redact;
use forgejo_core::types::{written_as_ssh_remote, written_as_url};
use forgejo_core::{Error, ErrorKind};

/// Why a value parser refused a value: a usage error's message, naming what to write instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal(String);

impl Refusal {
    /// A refusal with this message, with the credentials of any URL it quotes masked: the one
    /// way a refusal is made, so none can echo a password back.
    pub fn new(message: impl Into<String>) -> Self {
        let message = message.into();
        match redact::urls_in_text(&message) {
            Cow::Borrowed(_) => Self(message),
            Cow::Owned(masked) => Self(masked),
        }
    }

    /// The refusal behind a clap error, when a value parser of ours is what clap is reporting.
    pub fn in_clap(e: &clap::Error) -> Option<&Self> {
        if e.kind() != ClapKind::ValueValidation {
            return None;
        }
        std::error::Error::source(e)?.downcast_ref::<Self>()
    }

    /// Any value clap refused, as a refusal: one of our own parsers' as it was written, and one of
    /// clap's reworded to name the argument and what it takes. `None` when clap refused something
    /// other than a value (an unknown flag, a missing argument, `--help`).
    pub fn of_clap(e: &clap::Error) -> Option<Self> {
        if let Some(ours) = Self::in_clap(e) {
            return Some(ours.clone());
        }
        match e.kind() {
            // clap names no argument for this one; neither can its rewording.
            ClapKind::InvalidUtf8 => {
                Some(Self::new("a value on the command line is not UTF-8 text, which fjo needs"))
            }
            ClapKind::ValueValidation | ClapKind::InvalidValue => {
                let arg = context_str(e, ContextKind::InvalidArg)?;
                // Masked in every shape a value is typed, a bare `user:pass@host/…` included,
                // which the message's own masking cannot tell from prose.
                let value =
                    redact::typed(context_str(e, ContextKind::InvalidValue).unwrap_or_default());
                Some(Self::new(refused(e, arg, &value)))
            }
            _ => None,
        }
    }
}

/// A clap error that keeps clap's rendering, with the credentials masked in what it quotes of the
/// command line: `fjo ci view https://user:pass@host/…` is an unexpected argument, not a value.
pub fn masked(mut e: clap::Error) -> clap::Error {
    for kind in [ContextKind::InvalidArg, ContextKind::InvalidSubcommand, ContextKind::InvalidValue]
    {
        let shown = match e.get(kind) {
            Some(ContextValue::String(s)) => ContextValue::String(redact::typed(s)),
            Some(ContextValue::Strings(all)) => {
                ContextValue::Strings(all.iter().map(|s| redact::typed(s)).collect())
            }
            _ => continue,
        };
        e.insert(kind, shown);
    }
    e
}

/// The value parser for a branch, a tag, or any other name git gives a commit. No such name can
/// hold a `:` with `//` after it, so a URL is refused before it is sent as one, password and all.
pub fn ref_name(s: &str) -> Result<String, Refusal> {
    if written_as_url(s) || written_as_ssh_remote(s) {
        return Err(Refusal::new(format!(
            "{:?} is a URL, not the name of a branch, a tag or a commit",
            redact::typed(s)
        )));
    }
    Ok(s.to_owned())
}

/// The value parser for a user or an organization. Neither name can hold a `/`, and a URL sent as
/// one would take its password along.
pub fn account_name(s: &str) -> Result<String, Refusal> {
    not_url(s, "a user or an organization; give the name alone")
}

/// The value parser for a topic, which is lower-case letters, digits and dashes.
pub fn topic_name(s: &str) -> Result<String, Refusal> {
    not_url(s, "a topic")
}

fn not_url(s: &str, what: &str) -> Result<String, Refusal> {
    if written_as_url(s) {
        return Err(Refusal::new(format!("{:?} is a URL, not {what}", redact::typed(s))));
    }
    Ok(s.to_owned())
}

/// The value parser for a path in a repository: a URL is not one, and has no place in the page
/// address it would be put in.
pub fn repo_path(s: &str) -> Result<String, Refusal> {
    if written_as_url(s) {
        return Err(Refusal::new(format!(
            "{:?} is a URL, not a path in the repository; give the path alone, and the repository \
             with -R",
            redact::typed(s)
        )));
    }
    Ok(s.to_owned())
}

/// [`repo_path`] for a path that filters: one that names nothing, as an unset variable leaves it,
/// would filter nothing.
pub fn filter_path(s: &str) -> Result<String, Refusal> {
    if s.trim_matches(|c: char| c == '/' || c.is_whitespace()).is_empty() {
        return Err(Refusal::new(format!(
            "{s:?} names no file or directory; leave it out for the whole repository"
        )));
    }
    repo_path(s)
}

/// The value parser for a text to look for, which empty would find everything.
pub fn search_text(s: &str) -> Result<String, Refusal> {
    if s.trim().is_empty() {
        return Err(Refusal::new("the text to look for is empty; leave it out to list everything"));
    }
    Ok(s.to_owned())
}

fn context_str(e: &clap::Error, kind: ContextKind) -> Option<&str> {
    match e.get(kind)? {
        ContextValue::String(s) => Some(s),
        _ => None,
    }
}

/// What `arg` takes, worded from what clap knows of why it refused `value`.
fn refused(e: &clap::Error, arg: &str, value: &str) -> String {
    if let Some(ContextValue::Strings(valid)) = e.get(ContextKind::ValidValue)
        && !valid.is_empty()
    {
        let mut message =
            format!("{value:?} is not one of the values {arg} takes: {}", valid.join(", "));
        if let Some(near) = context_str(e, ContextKind::SuggestedValue) {
            message.push_str(&format!("; did you mean {near:?}?"));
        }
        return message;
    }
    let Some(why) = std::error::Error::source(e) else {
        return format!("{arg} takes a value, not an empty one");
    };
    if let Some(int) = why.downcast_ref::<ParseIntError>() {
        return match int.kind() {
            IntErrorKind::Empty => format!("{arg} takes a whole number, not an empty value"),
            IntErrorKind::PosOverflow => {
                format!("{arg} takes a whole number, and {value} is too large")
            }
            IntErrorKind::NegOverflow => {
                format!("{arg} takes a whole number, and {value} is too small")
            }
            IntErrorKind::Zero => format!("{arg} takes a whole number from 1, not {value:?}"),
            _ => format!("{arg} takes a whole number, not {value:?}"),
        };
    }
    if why.is::<ParseFloatError>() {
        return format!("{arg} takes a number, not {value:?}");
    }
    // clap's own range check: `{n} is not in {lo}..={hi}`, or `{lo}..{hi}` with `hi` excluded.
    let why = why.to_string();
    if let Some((_, bounds)) = why.split_once(" is not in ")
        && let Some(range) = range(bounds)
    {
        return format!("{arg} takes a whole number {range}, not {value:?}");
    }
    format!("{arg} does not take {value:?}: {why}")
}

/// A clap range, `lo..=hi` or `lo..hi`, in words; a bound at the type's limit goes unsaid.
fn range(bounds: &str) -> Option<String> {
    let (lo, hi, inclusive) = match bounds.split_once("..=") {
        Some((lo, hi)) => (lo, hi, true),
        None => bounds.split_once("..").map(|(lo, hi)| (lo, hi, false))?,
    };
    let lo: i128 = lo.parse().ok()?;
    let hi: i128 = hi.parse().ok()?;
    let hi = if inclusive { hi } else { hi - 1 };
    let unbounded_above = hi >= i128::from(i64::MAX);
    let unbounded_below = lo <= i128::from(i64::MIN);
    Some(match (unbounded_below, unbounded_above) {
        (false, true) => format!("of at least {lo}"),
        (true, false) => format!("of at most {hi}"),
        (true, true) => "of any size".to_owned(),
        (false, false) => format!("from {lo} to {hi}"),
    })
}

/// The value parser for a type whose own parse error is not a [`Refusal`]: the `forgejo_core` types
/// (`IssueIndex` and the other ids, `HexColor`, `AbbrevSha`, `RepoRef`), whose crate cannot name
/// `fjo`'s refusal. The parse error's message becomes the refusal's.
///
/// `#[arg(value_parser = crate::args::refusing::<IssueIndex>)]`. Without it the refusal is still a
/// usage error, but [`Refusal::of_clap`]'s generic `--flag does not take "x": …` wording.
pub fn refusing<T>(s: &str) -> Result<T, Refusal>
where
    T: FromStr,
    T::Err: fmt::Display,
{
    s.parse().map_err(|e: T::Err| Refusal::new(e.to_string()))
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refusal {}

impl From<Refusal> for Error {
    fn from(r: Refusal) -> Self {
        usage(r.0)
    }
}

impl From<Error> for Refusal {
    /// A usage error keeps its message; anything else is described as it would be printed on
    /// one line. Either keeps the command's hint, which the remedy that would have shown it does
    /// not survive this.
    fn from(e: Error) -> Self {
        match (e.kind(), e.ctx.hint.as_deref()) {
            (ErrorKind::Usage(message), None) => Self::new(message.clone()),
            (ErrorKind::Usage(message), Some(hint)) => Self::new(format!("{message}; {hint}")),
            _ => Self::new(forgejo_core::error::render::error_line(&e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: `commit list --path "$FILE"` with `FILE` unset listing every commit as
    /// though each had changed the file.
    #[test]
    fn a_filter_that_filters_nothing_is_refused() {
        for empty in ["", " ", "/", "//"] {
            assert!(filter_path(empty).is_err(), "{empty:?}");
        }
        assert_eq!(filter_path("/src/a b/").ok().as_deref(), Some("/src/a b/"));
        assert!(search_text("").is_err() && search_text(" ").is_err());
        assert_eq!(search_text(" rel").ok().as_deref(), Some(" rel"));
        for argv in [
            &["fjo", "commit", "list", "--path", ""][..],
            &["fjo", "commit", "list", "--not", ""],
            &["fjo", "branch", "list", "-S", ""],
        ] {
            let argv: Vec<std::ffi::OsString> = argv.iter().map(Into::into).collect();
            assert!(crate::cli::Parsed::from_argv(&argv).is_err(), "{argv:?}");
        }
    }

    fn refuse(_: &str) -> Result<String, Refusal> {
        Err(Refusal::new("write it as YYYY-MM-DD"))
    }

    /// Bug this prevents: a refusal from a typed argument printed in clap's layout, with clap's
    /// `invalid value` preamble, instead of as the usage error `fjo` printed before.
    #[test]
    fn a_refusal_comes_back_out_of_clap_whole() {
        let err = clap::Command::new("t")
            .arg(clap::Arg::new("v").long("v").value_parser(refuse))
            .try_get_matches_from(["t", "--v", "x"])
            .expect_err("the parser refuses");
        assert_eq!(Refusal::in_clap(&err), Some(&Refusal::new("write it as YYYY-MM-DD")));

        let e = Error::from(Refusal::new("write it as YYYY-MM-DD"));
        assert_eq!(e.exit_code(), 2);
        assert_eq!(Refusal::from(e), Refusal::new("write it as YYYY-MM-DD"));
    }

    /// Bug this prevents: a refusal built from a lookup `fjo` made itself, in a list it read,
    /// saying `(HTTP 404)` as if the server had answered so: the headline is the whole error's,
    /// which knows no server answered.
    #[test]
    fn a_refusal_from_a_local_miss_names_no_http_status() {
        let e = Error::new(ErrorKind::ResourceNotFound {
            kind: forgejo_core::error::Resource::Label,
            id: "bug".into(),
            slug: None,
            org: None,
            server_message: None,
        });
        assert_eq!(Refusal::from(e), Refusal::new("there is no label bug"));
    }

    #[test]
    fn clap_errors_of_its_own_are_not_refusals() {
        let err = clap::Command::new("t")
            .arg(clap::Arg::new("v").long("v").value_parser(clap::value_parser!(u8)))
            .try_get_matches_from(["t", "--v", "x"])
            .expect_err("not a number");
        assert_eq!(Refusal::in_clap(&err), None);
    }

    fn reworded(arg: clap::Arg, value: &str) -> Option<String> {
        let err = clap::Command::new("t")
            .arg(arg.long("v").allow_hyphen_values(true))
            .try_get_matches_from(["t", "--v", value])
            .expect_err("the parser refuses");
        Refusal::of_clap(&err).map(|r| r.to_string())
    }

    /// Bug this prevents: a value clap's own parser refused (`--limit abc`) printed in clap's
    /// layout, outside `FJO_ERROR_FORMAT=json`, while every other bad value is a usage error.
    /// The rewording names the flag and what it takes, as clap's did.
    #[test]
    fn a_value_claps_parsers_refuse_is_reworded_naming_the_flag() {
        let n = || clap::Arg::new("v").value_name("N");
        let number = n().value_parser(clap::value_parser!(u32));
        assert_eq!(
            reworded(number.clone(), "abc").as_deref(),
            Some(r#"--v <N> takes a whole number, not "abc""#)
        );
        assert_eq!(
            reworded(number.clone(), "-5").as_deref(),
            Some(r#"--v <N> takes a whole number from 0 to 4294967295, not "-5""#)
        );
        assert_eq!(
            reworded(number, "").as_deref(),
            Some("--v <N> takes a whole number, not an empty value")
        );
        assert_eq!(
            reworded(n().value_parser(clap::value_parser!(u64).range(1..)), "0").as_deref(),
            Some(r#"--v <N> takes a whole number of at least 1, not "0""#)
        );
        assert_eq!(
            reworded(n().value_parser(clap::value_parser!(i64)), "99999999999999999999").as_deref(),
            Some("--v <N> takes a whole number, and 99999999999999999999 is too large")
        );
        assert_eq!(
            reworded(n().value_parser(clap::value_parser!(f64)), "x").as_deref(),
            Some(r#"--v <N> takes a number, not "x""#)
        );
        assert_eq!(
            reworded(n().value_parser(["open", "closed"]), "opn").as_deref(),
            Some(
                r#""opn" is not one of the values --v <N> takes: open, closed; did you mean "open"?"#
            )
        );
        assert_eq!(
            reworded(n().value_parser(clap::value_parser!(std::path::PathBuf)), "").as_deref(),
            Some("--v <N> takes a value, not an empty one")
        );
    }

    /// Bug this prevents: a refused value that is a URL with a password in it echoed back whole,
    /// by clap's own parsers' rewording or by a message of ours that quotes it. Every way a
    /// refusal is made — [`Refusal::new`], [`Refusal::of_clap`] over one of clap's parsers and
    /// over one of ours ([`Refusal::in_clap`]), and from an [`Error`] — masks it.
    #[test]
    fn every_refusal_masks_a_password_it_quotes() {
        const SECRET: &str = "S3cr?tZq9";
        let typed = format!("https://user:{SECRET}@h/o/r");
        let quoting =
            |s: &str| -> Result<String, Refusal> { Err(Refusal::new(format!("{s:?} is no good"))) };
        let refused_by = |parser: clap::Arg| {
            let err = clap::Command::new("t")
                .arg(parser.long("v"))
                .try_get_matches_from(["t", "--v", &typed])
                .expect_err("the parser refuses");
            Refusal::of_clap(&err).expect("a value refusal").to_string()
        };
        let said = [
            Refusal::new(format!("{typed:?} is no good")).to_string(),
            refused_by(clap::Arg::new("v").value_parser(clap::value_parser!(u32))),
            refused_by(clap::Arg::new("v").value_parser(["open", "closed"])),
            refused_by(clap::Arg::new("v").value_parser(quoting)),
            Refusal::from(usage(format!("{typed:?} is no good"))).to_string(),
        ];
        for s in said {
            assert!(!s.contains("S3cr") && !s.contains("tZq9"), "{s}");
            assert!(s.contains("<redacted>@h/o/r"), "{s}");
        }
    }

    #[test]
    fn what_clap_refuses_that_is_not_a_value_keeps_claps_rendering() {
        let err = clap::Command::new("t")
            .arg(clap::Arg::new("v").long("v"))
            .try_get_matches_from(["t", "--w"])
            .expect_err("unknown flag");
        assert_eq!(Refusal::of_clap(&err), None);
    }
}
