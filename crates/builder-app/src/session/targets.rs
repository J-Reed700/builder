//! Where a session's calls may go besides its own profile: the targets the
//! router may move it to, its utility calls (`routing.small`) and memory
//! extraction (`memory.extraction_profile`), all through the config stack.
//!
//! `fixed` is the profile a remote host was started on with `--profile`. Such
//! a host lets no request select another profile, so nothing may move a
//! session there either; the session's own profile stays allowed, since it
//! was admitted when the session started. The terminal fixes none.

use anyhow::Result;
use builder_config::{Admission, Config, Profile, SessionInputs, Stack};
use std::sync::{Arc, Mutex};

/// The refusal of a move away from the profile a host fixes ([`admission`]),
/// typed so a caller can answer it apart from the others.
#[derive(Debug)]
pub struct HostFixesProfile;

impl std::fmt::Display for HostFixesProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The host fixes the endpoint profile")
    }
}

impl std::error::Error for HostFixesProfile {}

/// Whether `fixed` is a profile other than `name`.
pub fn fixes_another(fixed: Option<&str>, name: &str) -> bool {
    fixed.is_some_and(|fixed| fixed != name)
}

/// Whether a call to profile `name` would move a session on `stack` to a
/// profile `fixed` rules out.
fn pins_away_from(fixed: Option<&str>, stack: &Stack, name: &str) -> bool {
    name != stack.name() && fixes_another(fixed, name)
}

/// [`Stack::admission`] for a session on `stack`, under `fixed`: no role,
/// fallback or escalation may move the session to another profile than the
/// one fixed, as no request may select one. That refusal is a
/// [`HostFixesProfile`].
pub fn admission(
    stack: &Stack,
    user: &Config,
    inputs: Arc<Mutex<SessionInputs>>,
    fixed: Option<&str>,
) -> Admission {
    let admission = stack.admission(user.clone(), inputs);
    let Some(fixed) = fixed.map(str::to_owned) else {
        return admission;
    };
    let own = stack.name().to_owned();
    Admission::new(move |name, profile, same_endpoint| {
        if name != own && fixes_another(Some(&fixed), name) {
            return Err(HostFixesProfile.into());
        }
        admission.check(name, profile, same_endpoint)
    })
}

/// [`Stack::utility_target`] for a session running `running`, under `fixed`:
/// a `routing.small` that names a profile ruled out is not used, as the router
/// refuses a role that would move the session there ([`admission`]), and the
/// session's own profile serves its utility calls.
pub fn utility_target(
    stack: &Stack,
    user: &Config,
    running: &Profile,
    inputs: &SessionInputs,
    fixed: Option<&str>,
) -> Result<Option<Profile>> {
    let elsewhere = running
        .routing
        .small
        .as_ref()
        .and_then(|target| target.profile.as_deref())
        .is_some_and(|name| pins_away_from(fixed, stack, name));
    if elsewhere {
        return Ok(None);
    }
    stack.utility_target(user, running, inputs)
}

/// [`Stack::extraction_target`] under `fixed`, the way [`utility_target`] is:
/// a `memory.extraction_profile` that names a profile ruled out is not used,
/// and extraction runs on the utility profile, as it does when the setting is
/// unset.
pub fn extraction_target(
    stack: &Stack,
    user: &Config,
    inputs: &SessionInputs,
    fixed: Option<&str>,
) -> Result<Option<Profile>> {
    let elsewhere = user
        .memory
        .extraction_profile
        .as_deref()
        .map(str::trim)
        .is_some_and(|name| pins_away_from(fixed, stack, name));
    if elsewhere {
        return Ok(None);
    }
    stack.extraction_target(user, inputs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_config::{ProfileOverrides, RoleTarget};

    fn config() -> Config {
        let mut config = Config::default();
        let mut cloud = config.profiles["local"].clone();
        cloud.base_url = "https://api.example.com/v1".into();
        cloud.model = "cloud-model".into();
        config.profiles.insert("cloud".into(), cloud);
        config
    }

    fn inputs() -> SessionInputs {
        SessionInputs::read(&SessionInputs::fixed(
            &ProfileOverrides::default(),
            &ProfileOverrides::default(),
        ))
    }

    #[test]
    fn a_fixed_profile_keeps_utility_calls_off_another_profile() {
        let mut config = config();
        config.profiles.get_mut("local").unwrap().routing.small =
            Some(RoleTarget::parse("cloud/").unwrap());
        let stack = Stack::open(&config, &[], Some("local")).unwrap();
        let running = stack.base().clone();
        let utility = |fixed: Option<&str>| {
            utility_target(&stack, &config, &running, &inputs(), fixed)
                .unwrap()
                .map(|profile| profile.model)
        };
        assert_eq!(utility(None).as_deref(), Some("cloud-model"));
        assert_eq!(utility(Some("cloud")).as_deref(), Some("cloud-model"));
        assert_eq!(utility(Some("local")), None);
    }

    #[test]
    fn a_fixed_profile_keeps_memory_extraction_off_another_profile() {
        let mut config = config();
        config.memory.extraction_profile = Some("cloud".into());
        let stack = Stack::open(&config, &[], Some("local")).unwrap();
        let extraction = |fixed: Option<&str>| {
            extraction_target(&stack, &config, &inputs(), fixed)
                .unwrap()
                .map(|profile| profile.model)
        };
        assert_eq!(extraction(None).as_deref(), Some("cloud-model"));
        assert_eq!(extraction(Some("cloud")).as_deref(), Some("cloud-model"));
        assert_eq!(extraction(Some("local")), None);
    }

    #[test]
    fn a_fixed_profile_admits_the_sessions_own_profile_and_no_other() {
        let config = config();
        let stack = Stack::open(&config, &[], Some("local")).unwrap();
        let cloud = config.profiles["cloud"].clone();
        let local = config.profiles["local"].clone();
        let shared =
            || SessionInputs::fixed(&ProfileOverrides::default(), &ProfileOverrides::default());
        let fixed = admission(&stack, &config, shared(), Some("local"));
        assert!(fixed.check("local", &local, true).is_ok());
        let refused = fixed.check("cloud", &cloud, false).unwrap_err();
        assert!(format!("{refused:#}").contains("fixes the endpoint profile"));
        assert!(
            admission(&stack, &config, shared(), None)
                .check("cloud", &cloud, false)
                .is_ok()
        );
    }
}
