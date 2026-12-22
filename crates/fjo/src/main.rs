//! `fjo` — a Forgejo command-line client.
//!
//! # The two-phase parse
//!
//! Layer 2 is all 506 API operations as clap commands. Building that tree eagerly would cost
//! thousands of `Arg` allocations on **every** invocation, `fjo --version` included: five to
//! twenty milliseconds spent constructing a parser the user will never reach, in a tool whose
//! whole pre-network budget is under twenty-five. So `main` looks at `argv` first:
//!
//! * [`fjo_raw::peek`] compares a few `OsStr`s. If the first non-flag word is not `raw` (or its
//!   hidden alias `x`), it returns `None` in nanoseconds, having allocated nothing.
//! * When it does match, only the named subtree is built — twelve group stubs for
//!   `fjo raw --help`, one full command for `fjo raw repo create-pull-request`.
//! * Everything else goes through the small derive tree.
//!
//! Both roots carry the same global flags, from [`fjo::global`]. Layer 2's root is built here
//! rather than by [`fjo_raw::build`] for exactly that reason: the globals belong to the binary,
//! and hanging the `raw` subtree off our own root is how they reach it.

// This crate is `publish = false`, so its rustdoc exists for contributors, who read it with
// `--document-private-items`. Module docs here deliberately link to the private helpers they
// describe — that is the useful thing to link to when explaining how a module works — and those
// links resolve under that flag. Suppressing the lint keeps the links navigable rather than
// demoting sixteen of them to inert code spans. The published crates (forgejo-core, -model,
// -client) do NOT carry this allow: docs.rs renders no private items, so there a link to one is
// genuinely broken for the only audience that sees it.
#![allow(rustdoc::private_intra_doc_links)]
// See `fjo::output::stdout`.
#![deny(clippy::print_stdout, clippy::print_stderr)]

use std::ffi::OsString;
use std::process::ExitCode;

use fjo::cli::{Cmd, Parsed};
use fjo::exit::{self, Fail};
use fjo::global::GlobalOpts;
use forgejo_client::meta::OPS;
use forgejo_client::meta_types::lookup;

fn main() -> ExitCode {
    reset_sigpipe();
    let argv: Vec<OsString> = std::env::args_os().collect();
    exit::report(dispatch(&argv))
}

/// Restore `SIGPIPE` to its default disposition.
///
/// Rust's runtime sets `SIGPIPE` to `SIG_IGN` before `main`, so a write to a closed pipe returns
/// `EPIPE` instead of killing the process — and the standard library's `println!` then panics
/// with "failed printing to stdout". `fjo pr list | head -1` is a completely ordinary thing to
/// type, and without this it panics, prints a backtrace hint, and exits 101.
///
/// Restoring the default is what every other Unix CLI does; `crate::exit` additionally treats
/// `BrokenPipe` as success for the writes that do return an error before the signal lands.
#[cfg(unix)]
fn reset_sigpipe() {
    // `signal(2)` on a constant signal number with `SIG_DFL` has no preconditions to violate;
    // it is `unsafe` only because it is `extern "C"`. `unsafe` in the binary lives in this file
    // alone (here and in `StdoutToStderr`): `lib.rs` carries `forbid(unsafe_code)` and is a
    // separate crate root, so nothing else can follow these precedents by accident.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[cfg(not(unix))]
fn reset_sigpipe() {}

fn dispatch(argv: &[OsString]) -> Result<(), Fail> {
    // User aliases are expanded **before** either parse phase, because `fjo prs` is not a
    // subcommand either root knows about — the alias table is only readable once `config.toml`
    // has been. Returns `argv` unchanged, and reads nothing, when the first command word is not an
    // alias. See `fjo::cmd::alias`.
    let expanded = fjo::cmd::alias::expand(argv).map_err(Fail::from)?;
    let argv: &[OsString] = &expanded;

    // Nanoseconds, no allocation, and no layer-2 `Command` for anything that is not layer 2.
    if let Some(peeked) = fjo_raw::peek(argv) {
        return layer2(argv, peeked.group, peeked.leaf);
    }

    let parsed = Parsed::from_argv(argv)?;
    let mut globals = parsed.globals();
    fjo::cli::start(&mut globals, &parsed.leaf_path(), parsed.leaf())?;
    let _stdout = StdoutToStderr::divert_if(fjo::session::report_owns_stdout());
    let leaf = parsed.leaf();

    match &parsed.cli.command {
        Cmd::Api(args) => fjo::api::run(&globals, args, leaf).map_err(Fail::from),
        Cmd::Web(args) => fjo::web::run(&globals, args, leaf).map_err(Fail::from),
        Cmd::Porcelain(p) => p.run(&globals).map_err(Fail::from),
        // `peek` should have caught this; forward rather than assume it cannot happen.
        Cmd::Raw { .. } => {
            let peeked = fjo_raw::peek(argv).unwrap_or(fjo_raw::Peeked { group: None, leaf: None });
            layer2(argv, peeked.group, peeked.leaf)
        }
    }
}

/// Build the layer-2 root and run whatever it parsed.
fn layer2(argv: &[OsString], group: Option<&str>, leaf: Option<&str>) -> Result<(), Fail> {
    // The root is built by `fjo::raw::root` so that the 506-operation smoke test builds exactly
    // what runs here — see the comment there on why a duplicate flag name would be a panic.
    let matches = fjo::raw::parse(argv, group, leaf)?;
    let raw_matches = matches
        .subcommand_matches("raw")
        .or_else(|| matches.subcommand_matches("x"))
        .expect("`raw` is the only subcommand on this root");

    // `subcommand()` rather than `subcommand_matches("search")`: the latter *panics* when the
    // name is not a subcommand of the command that was built, and `search` is only present when
    // no group matched. Asking what was matched cannot be wrong.
    let (group_name, group_matches) = raw_matches
        .subcommand()
        .expect("`raw` sets subcommand_required, so clap has already refused a bare invocation");
    if group_name == "search" {
        let mut globals = GlobalOpts::from_chain(&[group_matches, raw_matches, &matches]);
        fjo::cli::start(&mut globals, "raw search", group_matches)?;
        return search(group_matches).map_err(Fail::from);
    }
    let (command_name, leaf_matches) =
        group_matches.subcommand().expect("each group sets subcommand_required");

    let op = lookup::op(OPS, group_name, command_name).ok_or_else(|| {
        // Unreachable in practice: the subtree was built from this very table, so anything clap
        // accepted is in it. A wrong answer here would be a table sorted differently from what
        // `lookup::op`'s binary search assumes, which is worth naming rather than unwrapping.
        forgejo_core::Error::new(forgejo_core::ErrorKind::Usage(format!(
            "`{group_name} {command_name}` parsed but is not in the operation table; \
             this is a bug in fjo — please report it"
        )))
    })?;

    // Globals may appear at any of four depths: `fjo --host x raw repo get`,
    // `fjo raw --host x repo get`, `fjo raw repo --host x get`, `fjo raw repo get --host x`.
    let mut globals = GlobalOpts::from_chain(&[leaf_matches, group_matches, raw_matches, &matches]);
    fjo::cli::start(&mut globals, &format!("raw {group_name} {command_name}"), leaf_matches)?;
    let _stdout = StdoutToStderr::divert_if(fjo::session::report_owns_stdout());
    fjo::raw::run(&globals, op, leaf_matches).map_err(Fail::from)
}

/// Stdout pointed at stderr while a command runs, and pointed back when this is dropped.
///
/// A dry run of a write with `--json` or `--jq` promises that stdout carries the JSON report and
/// nothing else, so `fjo … --dry-run --json | jq` always parses. The report is written by
/// `exit::report` after the command; whatever the command itself prints on the way — a table, a
/// "nothing to do" line, from any of the many places that write to stdout — goes to stderr, where
/// a person still sees it. Done here, at the file-descriptor level, because no list of call sites
/// stays complete, and here because `main` is the one place `unsafe` is allowed.
///
/// Best effort: if the descriptors cannot be swapped, output is left where it was.
struct StdoutToStderr {
    #[cfg(unix)]
    saved: libc::c_int,
    #[cfg(windows)]
    saved: windows_sys::Win32::Foundation::HANDLE,
}

impl StdoutToStderr {
    fn divert_if(on: bool) -> Option<Self> {
        use std::io::Write;
        if !on {
            return None;
        }
        // Anything already buffered belongs to the old stdout.
        let _ = fjo::output::stdout().flush();
        Self::swap()
    }

    #[cfg(unix)]
    fn swap() -> Option<Self> {
        // SAFETY: `dup` and `dup2` on the process's own standard descriptors, with every return
        // value checked; no Rust object owns descriptor 1 (std's `Stdout` writes to the number,
        // not to a handle it holds), so repointing it invalidates nothing.
        unsafe {
            let saved = libc::dup(libc::STDOUT_FILENO);
            if saved < 0 {
                return None;
            }
            if libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) < 0 {
                libc::close(saved);
                return None;
            }
            Some(Self { saved })
        }
    }

    #[cfg(windows)]
    fn swap() -> Option<Self> {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Console::{
            GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
        };
        // SAFETY: reading and replacing the process's standard handles; std's `Stdout` asks for
        // the handle on every write, so it follows the swap, and the saved handle is kept open.
        unsafe {
            let saved = GetStdHandle(STD_OUTPUT_HANDLE);
            let err = GetStdHandle(STD_ERROR_HANDLE);
            if saved == INVALID_HANDLE_VALUE || err == INVALID_HANDLE_VALUE {
                return None;
            }
            if SetStdHandle(STD_OUTPUT_HANDLE, err) == 0 {
                return None;
            }
            Some(Self { saved })
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn swap() -> Option<Self> {
        None
    }
}

impl Drop for StdoutToStderr {
    fn drop(&mut self) {
        use std::io::Write;
        let _ = fjo::output::stdout().flush();
        // SAFETY: restoring the descriptor/handle saved in `swap`, which nothing else closed.
        #[cfg(unix)]
        unsafe {
            libc::dup2(self.saved, libc::STDOUT_FILENO);
            libc::close(self.saved);
        }
        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::System::Console::SetStdHandle(
                windows_sys::Win32::System::Console::STD_OUTPUT_HANDLE,
                self.saved,
            );
        }
    }
}

/// `fjo raw search <words>`: the answer to "506 commands are undiscoverable".
fn search(m: &clap::ArgMatches) -> Result<(), forgejo_core::Error> {
    let terms: Vec<String> =
        m.get_many::<String>("terms").map(|v| v.cloned().collect()).unwrap_or_default();
    let hits = fjo_raw::search::search(OPS, &terms, fjo_raw::search::DEFAULT_LIMIT);
    fjo::cmd::support::print(&fjo_raw::search::render(&hits, &terms))
}
