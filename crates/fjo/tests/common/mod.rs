//! What every test that runs the built `fjo` shares.

use std::path::Path;

/// The variables that make `dir` the temporary directory of the `fjo` a test runs, on every
/// platform. A create that fails leaves what was typed there for `--recover`, and in the
/// machine's own one those drafts would stay, among a user's.
pub fn kept_in(dir: &Path) -> [(&'static str, &Path); 3] {
    ["TMPDIR", "TMP", "TEMP"].map(|variable| (variable, dir))
}
