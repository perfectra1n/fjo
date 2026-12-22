//! A value given as a file, or as `-` for stdin: a key, a signature, a secret, a password.
//!
//! Every flag that takes one (`--body-file`, `--password-file`, `user ssh-key add FILE`) reads
//! it here, so the rules are the same everywhere:
//!
//! - **`-` is stdin, and only a pipe.** Stdin is read through [`super::interact`], which refuses
//!   a terminal: reading one to end of file looks exactly like a hang.
//! - **The value is UTF-8 text.** Every API field these feed is a JSON string, so a binary file
//!   cannot be sent; the error names the flag and says to base64-encode it. A command that
//!   encodes the file itself (`avatar set`) reads it with [`read_bytes`].
//! - **How much of the bytes is the value is the caller's [`Shape`]**, chosen once per flag and
//!   documented on it: a key is byte-exact, a token written by `echo` loses its newline, a
//!   password is one line.
//! - **Empty after shaping is refused**, naming the flag: an empty secret, key or password is
//!   never what was meant, and the server's own refusal would not say which flag was empty.
//!
//! A *secret* (a value that must not be echoed, may be prompted for, and is not read under a dry
//! run) goes through [`super::interact::read_secret`], which calls [`read_value`] for its file
//! step. A value that is not secret calls [`read_value`] directly.

use std::fmt;
use std::io::Read;
use std::path::PathBuf;
use std::str::FromStr;

use forgejo_core::error::{Result, usage};

use super::interact;
use crate::args::Refusal;

/// A file argument where `-` means stdin, parsed at the clap boundary.
///
/// Usable as a clap value type: `#[arg(long, value_name = "FILE")] body_file: Option<FileArg>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileArg {
    /// `-`: whatever is piped into stdin.
    Stdin,
    /// A path, relative to the shell's directory (not `--cwd`'s; see `session::checkout_path`).
    Path(PathBuf),
}

impl FromStr for FileArg {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Refusal> {
        match s {
            "" => Err(Refusal::new("a file name is empty; pass a path, or - for stdin")),
            "-" => Ok(Self::Stdin),
            path => Ok(Self::Path(PathBuf::from(path))),
        }
    }
}

impl fmt::Display for FileArg {
    /// As it was typed: `-`, or the path.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stdin => f.write_str("-"),
            Self::Path(p) => write!(f, "{}", p.display()),
        }
    }
}

/// How much of the bytes read is the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// Byte for byte: a PEM key, an armoured signature, a secret given with `--body-file`.
    Verbatim,
    /// One trailing newline (and its `\r`) removed, never more: `echo x > f`, `printf '%s\n' x |`.
    /// A value may still span lines.
    TrimNewline,
    /// The first line only, without its line ending: a password, which cannot contain one. From
    /// stdin only that line is read, so what follows stays for whatever reads stdin next.
    FirstLine,
}

impl Shape {
    /// The value inside `text`.
    pub fn apply(self, text: &str) -> String {
        match self {
            Self::Verbatim => text.to_owned(),
            Self::TrimNewline => interact::strip_one_newline(text),
            Self::FirstLine => {
                text.split('\n').next().unwrap_or_default().trim_end_matches('\r').to_owned()
            }
        }
    }
}

/// The value `flag` names in `file`, shaped by `shape`.
///
/// A file is read whole; `-` reads stdin through [`interact::piped_bytes`], so a terminal is a
/// usage error ("`flag` -: nothing is piped into stdin"), not a hang. Not UTF-8, or empty after
/// shaping, is a usage error naming `flag`.
pub fn read_value(flag: &str, file: &FileArg, shape: Shape) -> Result<String> {
    read_with(flag, file, shape, &mut |missing| interact::piped_bytes(missing, shape))
}

/// [`read_value`], with stdin a parameter so a test needs no real one.
fn read_with(
    flag: &str,
    file: &FileArg,
    shape: Shape,
    stdin: &mut dyn FnMut(&str) -> Result<Vec<u8>>,
) -> Result<String> {
    shaped(
        bytes_of(flag, file, stdin)?,
        shape,
        || {
            format!(
                "{flag} {file} is not valid UTF-8, and the value is sent as JSON text; \
                 base64-encode a binary file first"
            )
        },
        || format!("{flag} {file} is empty"),
    )
}

/// How much of a file [`read_bytes`] looks at before it reads on.
const HEAD: u64 = 16;

/// The bytes `flag` names in `file`, for a binary value the caller encodes itself (an image).
///
/// `check` is given the first [`HEAD`] bytes, or all of fewer, before anything after them is read,
/// and no more than `most` are taken: `/dev/zero`, or a pipe that does not end, is refused rather
/// than read into memory.
pub fn read_bytes(
    flag: &str,
    file: &FileArg,
    most: u64,
    check: impl Fn(&[u8]) -> Result<()>,
) -> Result<Vec<u8>> {
    let failed = |e: std::io::Error| usage(format!("{flag} {file}: {e}"));
    let read = |mut input: &mut dyn Read| -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        (&mut input).take(HEAD).read_to_end(&mut bytes).map_err(failed)?;
        if bytes.is_empty() {
            return Err(usage(format!("{flag} {file} is empty")));
        }
        check(&bytes)?;
        input.take((most + 1).saturating_sub(HEAD)).read_to_end(&mut bytes).map_err(failed)?;
        if u64::try_from(bytes.len()).is_ok_and(|len| len <= most) {
            return Ok(bytes);
        }
        let most = i64::try_from(most).map_or_else(|_| most.to_string(), crate::args::bytes::human);
        Err(usage(format!("{flag} {file} is larger than {most}; nothing was sent")))
    };
    match file {
        FileArg::Stdin => {
            interact::piped(&format!("{flag} -: nothing is piped into stdin"), |input| read(input))
        }
        FileArg::Path(path) => read(&mut std::fs::File::open(path).map_err(failed)?),
    }
}

fn bytes_of(
    flag: &str,
    file: &FileArg,
    stdin: &mut dyn FnMut(&str) -> Result<Vec<u8>>,
) -> Result<Vec<u8>> {
    match file {
        FileArg::Stdin => stdin(&format!("{flag} -: nothing is piped into stdin")),
        FileArg::Path(path) => {
            std::fs::read(path).map_err(|e| usage(format!("{flag} {}: {e}", path.display())))
        }
    }
}

/// A value nothing on the command line gave: what is piped into stdin, shaped by `shape`. A
/// terminal, or a pipe that holds nothing after shaping, is a usage error saying `missing`,
/// which names the flag or argument that would have given it.
pub fn read_piped(missing: &str, shape: Shape) -> Result<String> {
    shaped(
        interact::piped_bytes(missing, shape)?,
        shape,
        || "stdin is not UTF-8 text".to_owned(),
        || missing.to_owned(),
    )
}

/// `bytes` as the value: UTF-8 (else a usage error saying `not_text`), shaped, and not empty
/// (else a usage error saying `empty`).
fn shaped(
    bytes: Vec<u8>,
    shape: Shape,
    not_text: impl FnOnce() -> String,
    empty: impl FnOnce() -> String,
) -> Result<String> {
    let text = String::from_utf8(bytes).map_err(|_| usage(not_text()))?;
    let value = shape.apply(&text);
    if value.is_empty() { Err(usage(empty())) } else { Ok(value) }
}

/// Refuse more than one of `files` reading stdin: it can be read once, and the second reader
/// would silently get nothing. Each entry is the flag as typed and its value, if given.
pub fn one_stdin(files: &[(&str, Option<&FileArg>)]) -> Result<()> {
    let dashes: Vec<&str> = files
        .iter()
        .filter(|(_, file)| matches!(file, Some(FileArg::Stdin)))
        .map(|(flag, _)| *flag)
        .collect();
    match dashes.as_slice() {
        [] | [_] => Ok(()),
        [first, rest @ ..] => Err(usage(format!(
            "{first} - and {} - both read stdin, which can be read once; give all but one of \
             them a file",
            rest.join(" - and ")
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(contents: &[u8]) -> (tempfile::TempDir, FileArg) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("value");
        std::fs::write(&path, contents).unwrap();
        (dir, FileArg::Path(path))
    }

    /// A stand-in for stdin: what a pipe would carry, or `None` for a terminal.
    fn stdin(piped: Option<&'static [u8]>) -> impl FnMut(&str) -> Result<Vec<u8>> {
        move |missing: &str| match piped {
            Some(bytes) => Ok(bytes.to_vec()),
            None => Err(usage(missing)),
        }
    }

    #[test]
    fn dash_is_stdin_and_anything_else_a_path() {
        assert_eq!("-".parse::<FileArg>().unwrap(), FileArg::Stdin);
        assert_eq!("./-x".parse::<FileArg>().unwrap(), FileArg::Path("./-x".into()));
        assert!("".parse::<FileArg>().is_err());
        assert_eq!(FileArg::Stdin.to_string(), "-");
        assert_eq!(FileArg::Path("a/b".into()).to_string(), "a/b");
    }

    #[test]
    fn a_file_value_loses_one_trailing_newline() {
        let (_d, f) = file(b"hunter2\n\n");
        assert_eq!(read_value("--x", &f, Shape::TrimNewline).unwrap(), "hunter2\n");
        let (_d, f) = file(b"hunter2\r\n");
        assert_eq!(read_value("--x", &f, Shape::TrimNewline).unwrap(), "hunter2");
    }

    #[test]
    fn each_shape_takes_what_it_says() {
        let text = "line one\r\nline two\n";
        assert_eq!(Shape::Verbatim.apply(text), text);
        assert_eq!(Shape::TrimNewline.apply(text), "line one\r\nline two");
        assert_eq!(Shape::FirstLine.apply(text), "line one");
        assert_eq!(Shape::FirstLine.apply("only"), "only");
        let (_d, f) = file(b"-----BEGIN-----\nAAAA\n-----END-----\n");
        assert_eq!(
            read_value("--key", &f, Shape::Verbatim).unwrap(),
            "-----BEGIN-----\nAAAA\n-----END-----\n"
        );
    }

    #[test]
    fn a_non_utf8_file_names_its_flag() {
        let (_d, f) = file(&[0xff, 0xfe]);
        let e = read_value("--body-file", &f, Shape::Verbatim).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().starts_with("--body-file "), "{e}");
        assert!(e.to_string().contains("base64"), "{e}");
    }

    #[test]
    fn an_empty_value_names_its_flag() {
        let (_d, f) = file(b"\n");
        let e = read_value("--password-file", &f, Shape::FirstLine).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--password-file") && e.to_string().contains("empty"));
        let e =
            read_with("--x", &FileArg::Stdin, Shape::Verbatim, &mut stdin(Some(b""))).unwrap_err();
        assert_eq!(e.to_string(), "--x - is empty");
    }

    #[test]
    fn a_missing_file_names_its_flag_and_path() {
        let e = read_value("--body-file", &FileArg::Path("/no/such/file".into()), Shape::Verbatim)
            .unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().starts_with("--body-file /no/such/file: "), "{e}");
    }

    /// Bug this prevents: `--body-file -` on a terminal reading to end of file, which looks like
    /// a hang. The refusal names the flag.
    #[test]
    fn stdin_on_a_terminal_is_a_usage_error_not_a_hang() {
        let e = read_with("--body-file", &FileArg::Stdin, Shape::Verbatim, &mut stdin(None))
            .unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert_eq!(e.to_string(), "--body-file -: nothing is piped into stdin");
        // Through the real seam, a terminal is refused before anything is read.
        let e = interact::piped_from(true, &mut std::io::empty(), "m", Shape::Verbatim);
        assert_eq!(e.unwrap_err().to_string(), "m");
        let piped = read_with("--x", &FileArg::Stdin, Shape::TrimNewline, &mut stdin(Some(b"v\n")));
        assert_eq!(piped.unwrap(), "v");
    }

    #[test]
    fn two_dashes_are_refused() {
        let dash = FileArg::Stdin;
        let path = FileArg::Path("k".into());
        assert!(one_stdin(&[("FILE", Some(&dash)), ("--signature", Some(&path))]).is_ok());
        assert!(one_stdin(&[("FILE", Some(&dash)), ("--signature", None)]).is_ok());
        let e = one_stdin(&[("FILE", Some(&dash)), ("--signature", Some(&dash))]).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().starts_with("FILE - and --signature - both read stdin"), "{e}");
    }
}
