//! Plans for destructive multi-target ops, their confirm tokens, and the confirmation gate.
//!
//! The token is the first 10 hex digits of FNV-1a-64 over the plan's canonical JSON: actions sorted
//! by target, struct fields in declaration order. Any state captured in the plan (HEAD, status
//! fingerprint, action, disposition) therefore changes the token.

use serde::Serialize;

use crate::error::GroveError;

/// What to do with uncommitted work in a target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Disposition {
    /// Refuse.
    #[default]
    None,
    /// WIP-commit to a `wip/` branch, then proceed.
    Wip,
    /// Discard.
    Force,
}

impl Disposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Disposition::None => "none",
            Disposition::Wip => "wip",
            Disposition::Force => "force",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmMode {
    /// No flag: print the plan and token, exit 3.
    Unconfirmed,
    /// Print the plan and token, exit 0.
    DryRun,
    /// Execute only if the recomputed token matches.
    Token(String),
    /// Execute without confirmation.
    Yes,
}

/// One target of a plan. Fields are hashed in this order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanAction {
    /// Absolute path of the target (worktree or repo dir).
    pub target: String,
    /// HEAD oid, if the target is a checkout with a commit.
    pub head: Option<String>,
    /// A status [`fingerprint`] ([`crate::worktree::Status::fingerprint`] for a worktree; one
    /// over every checkout for `repo remove`).
    pub status: Option<String>,
    /// e.g. `remove`, `keep`, `rename`.
    pub action: String,
    pub disposition: Disposition,
    /// Why this action was chosen (merged rule, lock state, ...). Part of the hash.
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Plan {
    pub actions: Vec<PlanAction>,
}

impl Plan {
    pub fn new(mut actions: Vec<PlanAction>) -> Plan {
        actions.sort_by(|a, b| a.target.cmp(&b.target));
        Plan { actions }
    }

    pub fn canonical_json(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("plan serializes")
    }

    pub fn token(&self) -> String {
        token_of(&self.canonical_json())
    }

    pub fn is_empty(&self) -> bool {
        self.actions.is_empty()
    }
}

pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

pub fn token_of(bytes: &[u8]) -> String {
    format!("{:016x}", fnv1a64(bytes))[..10].to_string()
}

/// A short stable fingerprint of raw bytes, e.g. status output.
pub fn fingerprint(bytes: &[u8]) -> String {
    format!("{:016x}", fnv1a64(bytes))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    Execute,
    /// Plan shown; exit 0 without acting.
    DryRun,
}

/// Decides whether a plan with `token` may execute. The caller prints the plan first in every
/// case; errors carry exit code 3.
pub fn gate(mode: &ConfirmMode, token: &str) -> Result<Gate, GroveError> {
    match mode {
        ConfirmMode::Unconfirmed => Err(GroveError::NeedsConfirmation {
            token: token.to_string(),
        }),
        ConfirmMode::DryRun => Ok(Gate::DryRun),
        ConfirmMode::Token(given) if given.trim().eq_ignore_ascii_case(token) => Ok(Gate::Execute),
        ConfirmMode::Token(given) => Err(GroveError::TokenMismatch {
            given: given.clone(),
            token: token.to_string(),
        }),
        ConfirmMode::Yes => Ok(Gate::Execute),
    }
}

/// The line printed under a plan telling the user how to proceed.
pub fn proceed_hint(token: &str) -> String {
    format!("confirm token: {token}\nto proceed, re-run with --confirm {token} (or --yes)")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action(target: &str, head: &str) -> PlanAction {
        PlanAction {
            target: target.into(),
            head: Some(head.into()),
            status: Some(fingerprint(b"")),
            action: "remove".into(),
            disposition: Disposition::None,
            reasons: vec!["merged(ancestor)".into()],
        }
    }

    #[test]
    fn fnv_matches_reference_vectors() {
        assert_eq!(fnv1a64(b""), 0xcbf29ce484222325);
        assert_eq!(fnv1a64(b"a"), 0xaf63dc4c8601ec8c);
        assert_eq!(fnv1a64(b"foobar"), 0x85944171f73967e8);
        assert_eq!(token_of(b"a"), "af63dc4c86");
    }

    #[test]
    fn token_is_order_independent_and_state_sensitive() {
        let a = Plan::new(vec![action("/r/b", "1"), action("/r/a", "2")]);
        let b = Plan::new(vec![action("/r/a", "2"), action("/r/b", "1")]);
        assert_eq!(a.token(), b.token());
        assert_eq!(a.token().len(), 10);

        let c = Plan::new(vec![action("/r/a", "2"), action("/r/b", "3")]);
        assert_ne!(a.token(), c.token());

        let mut d = b.clone();
        d.actions[0].disposition = Disposition::Wip;
        assert_ne!(a.token(), d.token());

        let mut e = b.clone();
        e.actions[0].status = Some(fingerprint(b"1 .M N... x\0"));
        assert_ne!(a.token(), e.token());
    }

    #[test]
    fn canonical_json_field_order() {
        let p = Plan::new(vec![action("/r/a", "2")]);
        let json = String::from_utf8(p.canonical_json()).unwrap();
        let pos = |k: &str| json.find(&format!("\"{k}\"")).unwrap();
        assert!(pos("target") < pos("head"));
        assert!(pos("head") < pos("status"));
        assert!(pos("status") < pos("action"));
        assert!(pos("action") < pos("disposition"));
    }

    #[test]
    fn gate_modes() {
        let t = "0123456789";
        assert!(matches!(
            gate(&ConfirmMode::Unconfirmed, t),
            Err(GroveError::NeedsConfirmation { .. })
        ));
        assert_eq!(gate(&ConfirmMode::DryRun, t).unwrap(), Gate::DryRun);
        assert_eq!(gate(&ConfirmMode::Yes, t).unwrap(), Gate::Execute);
        assert_eq!(
            gate(&ConfirmMode::Token(t.into()), t).unwrap(),
            Gate::Execute
        );
        assert_eq!(
            gate(&ConfirmMode::Token("0123456789".to_uppercase()), t).unwrap(),
            Gate::Execute
        );
        let err = gate(&ConfirmMode::Token("ffffffffff".into()), t).unwrap_err();
        assert_eq!(err.exit_code(), 3);
        assert!(err.to_string().contains(t));
    }
}
