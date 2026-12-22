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
