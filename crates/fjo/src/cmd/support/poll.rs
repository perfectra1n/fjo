//! What every watch loop shares: how often it polls, and how it says what changed.
//!
//! * **It never spins.** [`Interval`] refuses anything under a second, so the worst case is one
//!   poll a second rather than a loop hammering the instance.
//! * **It is interruptible, with no handler.** No `SIGINT` handler is installed: Ctrl-C keeps its
//!   default disposition and ends the process at once, in a sleep or in a request, and the shell
//!   reports 130. A handler (tokio's `ctrl_c`) cannot be removed once installed, so every
//!   Ctrl-C after the loop — in a final report, a later prompt — would be swallowed or delayed
//!   until something polled for it.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use crate::args::Refusal;
use crate::args::duration;

/// The shortest interval: one poll a second.
const MIN_INTERVAL: Duration = Duration::from_secs(1);
/// The longest interval: a loop that polls less than hourly is not watching.
const MAX_INTERVAL: Duration = Duration::from_secs(3_600);

/// Time between polls, `-i/--interval`: whole seconds from 1s to 1h.
///
/// Takes a bare number of seconds (`5`, as every `--interval` flag always has) or the duration
/// grammar (`5s`, `1m`, `1m30s`), rounded to the second. Displays as the duration grammar, which
/// parses back to the same value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interval(Duration);

impl Interval {
    /// The time between polls.
    pub fn get(self) -> Duration {
        self.0
    }
}

impl FromStr for Interval {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Refusal> {
        let interval = seconds(s)?;
        if interval < MIN_INTERVAL {
            return Err(Refusal::new(format!(
                "an interval of {s:?} would poll in a tight loop; it must be at least 1s"
            )));
        }
        if interval > MAX_INTERVAL {
            return Err(Refusal::new(format!("an interval of {s:?} is too long; at most 1h")));
        }
        Ok(Self(interval))
    }
}

impl fmt::Display for Interval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&span(self.0))
    }
}

/// `s` as whole seconds: a bare number of seconds, or the duration grammar rounded to the second.
fn seconds(s: &str) -> std::result::Result<Duration, Refusal> {
    let text = s.trim();
    if text.starts_with('-') {
        return Err(Refusal::new(format!("{s:?} is negative; a wait cannot be")));
    }
    if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) {
        return text
            .parse()
            .map(Duration::from_secs)
            .map_err(|_| Refusal::new(format!("{s:?} is too many seconds")));
    }
    const NANOS: i128 = 1_000_000_000;
    let too_long = || Refusal::new(format!("{s:?} is too long"));
    let rounded = duration::parse_nanos(s)?.checked_add(NANOS / 2).ok_or_else(too_long)? / NANOS;
    u64::try_from(rounded).map(Duration::from_secs).map_err(|_| too_long())
}

/// Whole seconds in the duration grammar, compact: `5s`, `1m30s`, `2h`.
fn span(d: Duration) -> String {
    duration::format_compact(i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// One watched thing as of one poll: what a loop compares across polls with [`changes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation<K> {
    /// What it is, stable across polls: a run's `(path, event)`, a check's context. Never the
    /// display name, which can change when a same-named sibling appears.
    pub key: K,
    /// What the line calls it in this poll.
    pub name: String,
    /// Its state word: `queued`, `in_progress`, `failure`, `pending`, ….
    pub outcome: String,
}

/// One line per observation whose state moved since the last poll: `ci.yml: in_progress →
/// failure`, or `ci.yml: queued` for one that was not there before. Matched by
/// [`Observation::key`], never by name.
pub fn changes<K: PartialEq>(before: &[Observation<K>], now: &[Observation<K>]) -> Vec<String> {
    now.iter()
        .filter_map(|s| match before.iter().find(|b| b.key == s.key) {
            Some(b) if b.outcome == s.outcome => None,
            Some(b) => Some(format!("{}: {} → {}", s.name, b.outcome, s.outcome)),
            None => Some(format!("{}: {}", s.name, s.outcome)),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use forgejo_core::error::Error;

    use super::*;

    fn interval(s: &str) -> Interval {
        s.parse().unwrap()
    }

    #[test]
    fn an_interval_is_bare_seconds_or_a_duration() {
        assert_eq!(interval("5").get(), Duration::from_secs(5));
        assert_eq!(interval("5s").get(), Duration::from_secs(5));
        assert_eq!(interval("1m30s").get(), Duration::from_secs(90));
        assert_eq!(interval("1h").get(), Duration::from_secs(3_600));
        assert_eq!(interval("1500ms").get(), Duration::from_secs(2));
    }

    /// Bug this prevents: a zero interval, which polls in a tight loop and looks like a
    /// client-side denial of service to the instance.
    #[test]
    fn interval_below_one_second_is_refused() {
        for bad in ["0", "0s", "400ms", "-5", "-1m", "61m", "3601", "", "5x"]
            .map(str::to_owned)
            .into_iter()
            .chain([format!("{}w", "9".repeat(400)), "9".repeat(20)])
        {
            let e = bad.parse::<Interval>().expect_err(&bad);
            assert_eq!(Error::from(e).exit_code(), 2, "{bad}");
        }
        let e = "0".parse::<Interval>().unwrap_err();
        assert!(e.to_string().contains("at least 1s"), "{e}");
    }

    #[test]
    fn an_interval_prints_as_it_parses() {
        for s in ["5", "90", "1m", "1h", "59m59s"] {
            let i = interval(s);
            assert_eq!(interval(&i.to_string()), i, "{s} -> {i}");
        }
        assert_eq!(interval("90").to_string(), "1m30s");
    }

    /// Matched by key across polls, so a renamed or newly appeared entry reads correctly.
    #[test]
    fn changes_name_each_move_once() {
        let seen = |key: u8, name: &str, outcome: &str| Observation {
            key,
            name: name.to_owned(),
            outcome: outcome.to_owned(),
        };
        let before = [seen(1, "ci.yml", "queued")];
        let now = [seen(1, "ci.yml (push)", "in_progress"), seen(2, "lint.yml", "queued")];
        assert_eq!(
            changes(&before, &now),
            ["ci.yml (push): queued → in_progress", "lint.yml: queued"]
        );
        assert!(changes(&now, &now).is_empty());
    }
}
