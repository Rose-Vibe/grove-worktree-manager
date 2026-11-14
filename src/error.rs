pub const EXIT_OK: u8 = 0;
pub const EXIT_ERROR: u8 = 1;
pub const EXIT_USAGE: u8 = 2;
pub const EXIT_NEEDS_CONFIRMATION: u8 = 3;
pub const EXIT_BLOCKED: u8 = 4;

/// Errors that map to a specific exit code. Everything else is an `anyhow::Error` and exits 1.
#[derive(Debug, thiserror::Error)]
pub enum GroveError {
    /// The plan was printed and needs `--confirm <token>` or `--yes`.
    #[error("confirmation required; re-run with --confirm {token} (or --yes)")]
    NeedsConfirmation { token: String },

    /// `--confirm` was given but the recomputed plan hashes differently.
    #[error("the plan changed since token {given} was issued; the new token is {token}")]
    TokenMismatch { given: String, token: String },

    /// A single explicit target was refused.
    #[error("blocked: {}", reasons.join("; "))]
    Blocked { reasons: Vec<String> },

    /// One or more hooks failed. Before-hook failures abort; after-hook failures are reported at the end.
    #[error("{} hook(s) failed: {}", failures.len(), failures.iter().map(|f| f.to_string()).collect::<Vec<_>>().join("; "))]
    HooksFailed {
        failures: Vec<crate::hooks::HookFailure>,
    },

    /// The command already reported what went wrong; exit with this code without printing more.
    #[error("exit {0}")]
    Silent(u8),
}

impl GroveError {
    pub fn exit_code(&self) -> u8 {
        match self {
            GroveError::NeedsConfirmation { .. } | GroveError::TokenMismatch { .. } => {
                EXIT_NEEDS_CONFIRMATION
            }
            GroveError::Blocked { .. } => EXIT_BLOCKED,
            GroveError::HooksFailed { .. } => EXIT_ERROR,
            GroveError::Silent(code) => *code,
        }
    }
}

pub fn exit_code_for(err: &anyhow::Error) -> u8 {
    err.downcast_ref::<GroveError>()
        .map(GroveError::exit_code)
        .unwrap_or(EXIT_ERROR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes() {
        let e: anyhow::Error = GroveError::NeedsConfirmation { token: "x".into() }.into();
        assert_eq!(exit_code_for(&e), 3);
        let e: anyhow::Error = GroveError::Blocked {
            reasons: vec!["dirty".into()],
        }
        .into();
        assert_eq!(exit_code_for(&e), 4);
        let e = anyhow::anyhow!("plain").context("ctx");
        assert_eq!(exit_code_for(&e), 1);
        let e: anyhow::Error = anyhow::Error::from(GroveError::Silent(4)).context("wrapped");
        assert_eq!(exit_code_for(&e), 4);
    }
}
