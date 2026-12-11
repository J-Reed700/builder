//! The role table: what each role resolves to, for `/routing` and the remote
//! settings.

use super::MacroPhaseRouter;
use builder_config::ROUTING_ROLES;

/// One role of [`RoleTable`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleRow {
    pub role: &'static str,
    /// The target as written (`model`, `profile/model` or `profile/`), if set.
    pub target: Option<String>,
    pub resolved: Option<RoleResolved>,
    /// Why the session would not adopt this target, if it would not.
    pub refusal: Option<String>,
}

/// The profile and model a role's target resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleResolved {
    pub profile: String,
    pub model: String,
    pub base_url: String,
}

/// The session's roles as the router would use them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleTable {
    pub rows: Vec<RoleRow>,
    pub escalate_on_stall: bool,
    pub max_review_cycles: u8,
}

impl MacroPhaseRouter {
    /// What each role resolves to, and whether the session would refuse it.
    /// The refusal is what the router itself would meet: a target that does
    /// not resolve, or one [`Admission`] refuses (the same check every
    /// proposed move passes), so no second copy of the rules exists.
    pub fn role_table(&self) -> RoleTable {
        let routing = self.routing();
        let rows = ROUTING_ROLES
            .into_iter()
            .map(|role| {
                let Some(target) = routing.target(role) else {
                    return RoleRow {
                        role,
                        target: None,
                        resolved: None,
                        refusal: None,
                    };
                };
                let mut row = RoleRow {
                    role,
                    target: Some(target.to_string()),
                    resolved: None,
                    refusal: None,
                };
                match self.resolve_target(target) {
                    Ok(resolved) => {
                        row.refusal = self
                            .admitted(&resolved)
                            .err()
                            .map(|error| format!("{error:#}"));
                        row.resolved = Some(RoleResolved {
                            profile: resolved.profile_name,
                            model: resolved.profile.model,
                            base_url: resolved.profile.base_url,
                        });
                    }
                    Err(error) => row.refusal = Some(format!("{error:#}")),
                }
                row
            })
            .collect();
        RoleTable {
            rows,
            escalate_on_stall: routing.escalate_on_stall,
            max_review_cycles: routing.max_review_cycles,
        }
    }
}
