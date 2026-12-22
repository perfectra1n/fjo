//! `--yes`, the flag that skips a destructive command's confirmation.

// No doc comment on the struct on purpose: clap would make it the `about` of every command that
// flattens it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::Args)]
pub struct YesArg {
    /// Skip the confirmation
    #[arg(long)]
    pub yes: bool,
}

impl YesArg {
    /// Whether `--yes` was given, so the confirmation is skipped.
    pub fn given(self) -> bool {
        self.yes
    }
}

#[cfg(test)]
mod tests {
    /// Bug this prevents: `--yes` described four ways ("Do not ask for confirmation", "Do not
    /// confirm before running the task", …) across the leaves that take it, so a reader could not
    /// tell whether they did the same thing. Every `--yes` is this flag, with this help.
    #[test]
    fn every_yes_flag_says_the_same_thing() {
        fn walk(cmd: &clap::Command, path: &str, out: &mut Vec<String>) {
            for a in cmd.get_arguments().filter(|a| a.get_long() == Some("yes")) {
                let help = a.get_help().map(ToString::to_string).unwrap_or_default();
                if help != "Skip the confirmation" {
                    out.push(format!("{path}: {help:?}"));
                }
            }
            for sc in cmd.get_subcommands() {
                walk(sc, &format!("{path} {}", sc.get_name()), out);
            }
        }
        let mut odd = Vec::new();
        walk(&crate::cli::command(), "fjo", &mut odd);
        assert!(odd.is_empty(), "--yes with another wording:\n{}", odd.join("\n"));
    }
}
