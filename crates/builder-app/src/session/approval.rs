//! How much a session may do without asking: the approval mode a request may
//! choose under the session's ceiling.

use crate::agent::ApprovalMode;

/// How far a mode lets the agent go without asking: read-only, then ask, then
/// trust.
fn reach(mode: ApprovalMode) -> u8 {
    match mode {
        ApprovalMode::ReadOnly => 0,
        ApprovalMode::Ask => 1,
        ApprovalMode::Trust => 2,
    }
}

/// A requested mode that would let the agent go further than the ceiling.
#[derive(Debug, PartialEq, Eq)]
pub struct AboveCeiling {
    pub requested: ApprovalMode,
    pub ceiling: ApprovalMode,
}

/// `requested`, when `ceiling` allows it: a session may keep or tighten its
/// approval mode, never go above its ceiling (trust, then ask, then
/// read-only). The terminal's ceiling is read-only for a session started
/// read-only, and there is none otherwise; a remote host's is the
/// `--approval` it was started with.
pub fn admit_approval(
    requested: ApprovalMode,
    ceiling: Option<ApprovalMode>,
) -> Result<ApprovalMode, AboveCeiling> {
    match ceiling {
        Some(ceiling) if reach(requested) > reach(ceiling) => {
            Err(AboveCeiling { requested, ceiling })
        }
        _ => Ok(requested),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mode_may_keep_or_tighten_the_ceiling_and_never_lift_it() {
        use ApprovalMode::{Ask, ReadOnly, Trust};
        for mode in [ReadOnly, Ask, Trust] {
            assert_eq!(admit_approval(mode, None), Ok(mode));
            assert_eq!(admit_approval(mode, Some(Trust)), Ok(mode));
        }
        assert_eq!(admit_approval(ReadOnly, Some(Ask)), Ok(ReadOnly));
        assert_eq!(
            admit_approval(Trust, Some(Ask)),
            Err(AboveCeiling {
                requested: Trust,
                ceiling: Ask
            })
        );
        assert_eq!(admit_approval(ReadOnly, Some(ReadOnly)), Ok(ReadOnly));
        assert!(admit_approval(Ask, Some(ReadOnly)).is_err());
    }
}
