//! Flags whose values are an open enum: the generated spec enums, and the few sets the server
//! documents without the specification enumerating them.
//!
//! Two parsers, because the flags they replace differ in leniency and that must not change:
//!
//! * [`open_enum`] lists `KNOWN` for help and completion but accepts any string, which becomes
//!   the enum's `Unknown` arm and reaches the server verbatim. A newer instance may well accept a
//!   value this build's specification does not list (see `forgejo_model::open_enum`).
//! * [`known_enum`] accepts only `KNOWN`, for a flag that has always rejected anything else.
//!
//! clap's own `PossibleValuesParser` is the strict one; it is not used for the lenient one
//! because it rejects.

use std::ffi::OsStr;
use std::marker::PhantomData;

use clap::builder::{PossibleValue, PossibleValuesParser, TypedValueParser};
use forgejo_model::OpenEnum;

/// The lenient parser [`open_enum`] returns.
#[derive(Debug)]
pub struct OpenEnumParser<E>(PhantomData<fn() -> E>);

impl<E> Clone for OpenEnumParser<E> {
    fn clone(&self) -> Self {
        Self(PhantomData)
    }
}

/// Parse a flag into the open enum `E`, accepting any string.
///
/// `E::KNOWN` is offered as the possible values, so completion suggests them. A flag whose help
/// describes the values in prose rather than as a `[possible values: ..]` list keeps it that way
/// with `hide_possible_values = true`.
pub fn open_enum<E>() -> OpenEnumParser<E>
where
    E: OpenEnum + Clone + Send + Sync + 'static,
{
    OpenEnumParser(PhantomData)
}

impl<E> TypedValueParser for OpenEnumParser<E>
where
    E: OpenEnum + Clone + Send + Sync + 'static,
{
    type Value = E;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        _arg: Option<&clap::Arg>,
        value: &OsStr,
    ) -> Result<E, clap::Error> {
        let text = value
            .to_str()
            .ok_or_else(|| clap::Error::new(clap::error::ErrorKind::InvalidUtf8).with_cmd(cmd))?;
        Ok(E::from(text))
    }

    fn possible_values(&self) -> Option<Box<dyn Iterator<Item = PossibleValue> + '_>> {
        Some(Box::new(E::KNOWN.iter().copied().map(PossibleValue::new)))
    }
}

/// Parse a flag into the open enum `E`, rejecting anything outside `E::KNOWN` exactly as a
/// `value_parser = [..]` list does, with the same help and the same error.
pub fn known_enum<E>() -> impl TypedValueParser<Value = E>
where
    E: OpenEnum + Clone + Send + Sync + 'static,
{
    PossibleValuesParser::new(E::KNOWN).map(|s| E::from(s.as_str()))
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use forgejo_model::VisibilityMode;

    use super::*;

    #[derive(Debug, Parser)]
    struct Cli {
        #[arg(long, value_parser = open_enum::<VisibilityMode>())]
        open: Option<VisibilityMode>,
        #[arg(long, value_parser = known_enum::<VisibilityMode>())]
        known: Option<VisibilityMode>,
    }

    /// Bug this prevents: typing a lenient flag making it reject a value a newer server accepts.
    #[test]
    fn the_open_parser_accepts_an_unknown_value_verbatim() {
        let cli = Cli::try_parse_from(["fjo", "--open", "secret"]).map_err(|e| e.to_string());
        assert_eq!(cli.map(|c| c.open), Ok(Some(VisibilityMode::Unknown("secret".to_owned()))));
        let cli = Cli::try_parse_from(["fjo", "--open", "limited"]).map_err(|e| e.to_string());
        assert_eq!(cli.map(|c| c.open), Ok(Some(VisibilityMode::Limited)));
    }

    /// And typing a strict flag must not loosen it.
    #[test]
    fn the_known_parser_still_rejects_an_unknown_value() {
        let err = Cli::try_parse_from(["fjo", "--known", "secret"]).map(|c| c.known);
        let err = err.err().map(|e| e.kind());
        assert_eq!(err, Some(clap::error::ErrorKind::InvalidValue));
        let cli = Cli::try_parse_from(["fjo", "--known", "private"]).map_err(|e| e.to_string());
        assert_eq!(cli.map(|c| c.known), Ok(Some(VisibilityMode::Private)));
    }

    /// Both offer the known values to help and completion.
    #[test]
    fn both_list_the_known_values() {
        let names = |p: Option<Box<dyn Iterator<Item = PossibleValue> + '_>>| -> Vec<String> {
            p.into_iter().flatten().map(|v| v.get_name().to_owned()).collect()
        };
        assert_eq!(names(open_enum::<VisibilityMode>().possible_values()), VisibilityMode::KNOWN);
        assert_eq!(names(known_enum::<VisibilityMode>().possible_values()), VisibilityMode::KNOWN);
    }
}
