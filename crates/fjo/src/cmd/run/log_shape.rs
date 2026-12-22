//! How a job's log is printed: with or without its timestamps, and how much of its end.
//!
//! Forgejo starts every line of a job's log with the RFC 3339 instant the runner saw it
//! (`2026-09-10T12:00:00.1234567Z make test`; `FormatLog` in `modules/actions/log.go`). That is
//! noise to a reader and breaks `grep '^error'`, so it is left out unless `--timestamps` keeps it,
//! in `run logs`, `run view --log` and `ci logs` alike.

use std::num::NonZeroUsize;

use clap::Args as ClapArgs;
use jiff::Timestamp;

/// How job logs are printed; flattened into `run logs`, `run view` and `ci logs`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ClapArgs)]
pub struct LogShape {
    /// Keep the timestamp Forgejo starts every log line with
    #[arg(long)]
    pub timestamps: bool,
    /// Only the last N lines of each job's log
    #[arg(long, value_name = "N", value_parser = crate::args::refusing::<NonZeroUsize>)]
    pub tail: Option<NonZeroUsize>,
}

/// `line` without the timestamp it starts with, or all of it when it starts with none. The line's
/// ending stays, so a line that is only a timestamp is an empty line.
pub(super) fn without_stamp(line: &str) -> &str {
    let end = line.find([' ', '\r', '\n']).unwrap_or(line.len());
    let (first, rest) = line.split_at(end);
    // A date alone is not what Forgejo writes, and jiff would not read it as an instant either.
    if first.parse::<Timestamp>().is_err() {
        return line;
    }
    rest.strip_prefix(' ').unwrap_or(rest)
}

/// One job's log as `how` asks for it.
pub(crate) fn shape(log: &str, how: LogShape) -> String {
    let lines: Vec<&str> = log.split_inclusive('\n').collect();
    let from = how.tail.map_or(0, |n| lines.len().saturating_sub(n.get()));
    lines
        .into_iter()
        .skip(from)
        .map(|line| if how.timestamps { line } else { without_stamp(line) })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG: &str = "\
2026-09-10T12:00:00.0000000Z checkout
2026-09-10T12:00:05.0000000Z α: one failed
  at foo.rs:12
2026-09-10T12:00:06.0000000Z
2026-09-10T12:00:07.0000000Z βγ";

    fn how(timestamps: bool, tail: usize) -> LogShape {
        LogShape { timestamps, tail: NonZeroUsize::new(tail) }
    }

    /// Bug this prevents: a line with no timestamp losing its first word, or an empty line's
    /// ending going with its timestamp, which joins the next line to it.
    #[test]
    fn a_timestamp_goes_and_nothing_else_does() {
        assert_eq!(shape(LOG, how(false, 0)), "checkout\nα: one failed\n  at foo.rs:12\n\nβγ");
        assert_eq!(shape(LOG, how(true, 0)), LOG);
        for line in ["", "\n", "2026-09-10 was a Thursday\n", "not-a-time and text", "12 apples"] {
            assert_eq!(without_stamp(line), line);
        }
        assert_eq!(without_stamp("2026-09-10T12:00:00Z\r\n"), "\r\n");
        assert_eq!(without_stamp("2026-09-10T12:00:00Z   indented\n"), "  indented\n");
    }

    #[test]
    fn tail_counts_lines_from_the_end() {
        assert_eq!(shape(LOG, how(false, 1)), "βγ");
        assert_eq!(shape(LOG, how(false, 2)), "\nβγ");
        assert_eq!(shape(LOG, how(false, 99)), shape(LOG, how(false, 0)));
        assert_eq!(shape("", how(false, 3)), "");
    }
}
