//! The session's own settings: its overrides as the agent runs them, saving
//! them to the session profile in config.toml, and the pipeline.

use super::{Notice, Session, targets};
use crate::agent::Agent;
use anyhow::{Context, Result, ensure};
use builder_config::{
    Config, ModelSettings, PipelineSettings, Profile, ProfileOverrides, SessionProfileRepository,
};
use builder_provider::Endpoint;
use std::path::Path;

/// The profile the session runs for `overrides` over `base`. One rule decides
/// its model: the user's explicit model override if there is one, else the
/// model routing has put the session on, `routed_model` (an automatic swap is
/// never stored as an override, and rebuilding the profile for another setting
/// must not undo it), which is the base's until routing moves it.
pub fn effective_profile(
    base: &Profile,
    overrides: &ProfileOverrides,
    routed_model: &str,
) -> Result<Profile> {
    if overrides.get("model").is_none() && routed_model != base.model {
        let mut routed_base = base.clone();
        // A managed server stays what the profile launches it for.
        routed_base.local_server = base.launched_local_server();
        routed_base.model = routed_model.to_owned();
        return overrides.apply_to(&routed_base);
    }
    overrides.apply_to(base)
}

impl Session {
    /// Run the agent on `candidate` as the session's overrides, then keep them
    /// and save the record. The agent is rebuilt first, so a candidate that
    /// cannot be applied changes nothing, and the router is told which server
    /// the agent is on, since an override may have moved it.
    pub async fn apply_override_candidate(
        &mut self,
        candidate: ProfileOverrides,
        agent: &mut Agent<Endpoint>,
        store: &mut dyn SessionProfileRepository,
    ) -> Result<()> {
        // Removing the model override returns the session to the base's model,
        // not to the one that override had chosen.
        let routed_model =
            if self.overrides().get("model").is_some() && candidate.get("model").is_none() {
                self.stack.base().model.clone()
            } else {
                self.session_model().to_owned()
            };
        let effective = effective_profile(self.stack.base(), &candidate, &routed_model)?;
        let roles = self.roles_with(&candidate, &effective.routing);
        self.refresh_agent(agent, effective).await?;
        if let Some(roles) = roles {
            self.router.sync_external_routing(&roles);
        }
        *self.overrides_mut() = candidate;
        self.save_record(store, &agent.session)
    }

    /// Write `snapshot`, some or all of the session's own overrides, to the
    /// session profile in config.toml and end them in the session: the stored
    /// profile takes them, the agent is rebuilt without them as one that
    /// `/set` changed ([`Self::refresh_agent`]), and the session's record is
    /// written. The one transaction `/set save` and `/routing save` share.
    ///
    /// The second value is the warning [`Config::update`] gives when the file
    /// was written but may not have reached the disk.
    pub async fn save_to_config(
        &mut self,
        agent: &mut Agent<Endpoint>,
        store: &mut dyn SessionProfileRepository,
        snapshot: ProfileOverrides,
    ) -> Result<Option<String>> {
        let mut base = self.stack.base().clone();
        // The session's own overrides only: not a model's entry, the
        // project's values or this run's flags, none of which belong in the
        // stored profile.
        let warning = persist_profile_update(
            &self.config_home,
            &self.profile_name,
            &mut self.config,
            &mut base,
            |profile| {
                *profile = snapshot.apply_to_stored(profile)?;
                Ok(())
            },
        )?;
        self.stack = self.stack.clone().with_base(base);
        for (key, _) in snapshot.iter() {
            self.overrides_mut().reset_key(&key)?;
        }
        self.sync_router_profiles();
        let effective = self.home_profile()?;
        self.refresh_agent(agent, effective).await?;
        let profile_name = self.profile_name.clone();
        self.sync_router_home_for(&profile_name);
        self.save_record(store, &agent.session)?;
        Ok(warning)
    }

    /// Save `model` as the session profile's model in `config.toml`. The value
    /// is [`Config::update`]'s warning, as for [`Self::save_to_config`].
    pub fn save_model_to_config(&mut self, model: &str) -> Result<Option<String>> {
        let mut base = self.stack.base().clone();
        let warning = persist_profile_update(
            &self.config_home,
            &self.profile_name,
            &mut self.config,
            &mut base,
            |profile| {
                profile.model = model.to_owned();
                Ok(())
            },
        )?;
        self.stack = self.stack.clone().with_base(base);
        self.sync_router_profiles();
        let profile_name = self.profile_name.clone();
        self.sync_router_home_for(&profile_name);
        Ok(warning)
    }

    /// Save `settings` as `[profiles.<profile_name>.models."<model>"]` in
    /// `config.toml`, and have the session, the router and the agent's utility
    /// calls use it from here on. An empty `settings` removes the entry, so the
    /// model inherits from its profile again.
    ///
    /// Nothing is written when the session could not run on the result, with
    /// its own overrides over it, nor when the entry changed in the file since
    /// the session read it. An error after that says the settings were saved.
    pub async fn save_model_settings(
        &mut self,
        profile_name: &str,
        model: &str,
        settings: ModelSettings,
        agent: &mut Agent<Endpoint>,
    ) -> Result<Option<String>> {
        ensure!(!model.trim().is_empty(), "Model name cannot be empty");
        let warning = if profile_name == self.profile_name {
            let mut base = self.stack.base().clone();
            apply_model_settings_entry(&mut base, model, &settings)?;
            // The model it runs now, and the one routing returns it to.
            let returns_here = self.router.home_profile_name() == self.profile_name;
            let home = returns_here.then(|| self.router.home_model());
            for runs in std::iter::once(self.session_model()).chain(home) {
                effective_profile(&base, self.overrides(), runs).context(
                    "Nothing was saved: these values do not fit what this session sets itself",
                )?;
            }
            base.clone_from(self.stack.base());
            let warning = persist_profile_update(
                &self.config_home,
                &self.profile_name,
                &mut self.config,
                &mut base,
                |profile| apply_model_settings_entry(profile, model, &settings),
            )?;
            self.stack = self.stack.clone().with_base(base);
            warning
        } else {
            let entry = |config: &Config| {
                let profile = config.profiles.get(profile_name)?;
                profile.models.get(model).cloned()
            };
            let known = entry(&self.config);
            let ((), warning) = self.config.update(&self.config_home, None, |latest| {
                ensure!(
                    entry(latest) == known,
                    "The settings of '{model}' on '{profile_name}' changed in config.toml meanwhile; nothing was saved. Save again to replace them"
                );
                let profile = latest
                    .profiles
                    .get_mut(profile_name)
                    .with_context(|| format!("Profile '{profile_name}' no longer exists"))?;
                apply_model_settings_entry(profile, model, &settings)?;
                profile.validate()
            })?;
            warning
        };

        self.sync_router_profiles();
        let running = self.home_profile()?;
        let taken = if profile_name == self.profile_name {
            self.refresh_agent(agent, running).await
        } else {
            // The agent stays as it is, but `routing.small` may name the model.
            self.route_utility_for(agent, &running)
        };
        taken.context("Saved to config.toml, but this session could not take the settings")?;
        self.sync_router_home_for(profile_name);
        Ok(warning)
    }

    fn sync_router_profiles(&mut self) {
        self.router.refresh_profiles(self.config.profiles.clone());
        self.router.set_admission(targets::admission(
            &self.stack,
            &self.config,
            self.inputs.clone(),
            self.fixed.as_deref(),
        ));
    }

    fn sync_router_home_for(&mut self, profile_name: &str) {
        if profile_name == self.router.home_profile_name()
            && let Err(error) = self.refresh_router_home()
        {
            self.notices.push(Notice::Problem(error.context(
                "Saved, but the profile routing returns to could not be refreshed",
            )));
        }
    }

    /// Give the router its home profile as `config.toml` has it now, on the
    /// model and with the roles it has. A run that returns there from another
    /// profile takes the router's copy.
    fn refresh_router_home(&mut self) -> Result<()> {
        let name = self.router.home_profile_name();
        let model = self.router.home_model();
        let mut home = if name == self.profile_name {
            effective_profile(self.stack.base(), self.overrides(), model)?
        } else {
            self.derive_switch(name, Some(model), false)?.profile
        };
        home.routing.clone_from(self.router.routing());
        self.router.sync_external_home(&home);
        Ok(())
    }

    /// The model the session's own profile runs: the one routing has put the
    /// agent on, or while a role has the agent on another profile than the
    /// session's, the model of the profile it left.
    pub fn session_model(&self) -> &str {
        if self.agent_is_elsewhere() {
            self.router.home_model()
        } else {
            self.router.active_model()
        }
    }

    /// The session's own profile as it runs, or would run on returning to it
    /// while a role has the agent on another profile.
    pub fn home_profile(&self) -> Result<Profile> {
        effective_profile(self.stack.base(), self.overrides(), self.session_model())
    }

    /// The roles the router routes by once the session's overrides are
    /// `candidate`, which give its own profile `effective`, after a routed
    /// move the session followed to another profile. The router keeps the
    /// roles of the profile the session came from, so only those the change
    /// touches move: one it sets or unsets is as it says, and one whose
    /// override ends is as that profile has it. `None` where the router takes
    /// its roles from the session's own profile instead.
    fn roles_with(
        &self,
        candidate: &ProfileOverrides,
        effective: &builder_config::RoleRouting,
    ) -> Option<builder_config::RoleRouting> {
        if !self.router.is_away_from_home() || self.agent_is_elsewhere() {
            return None;
        }
        let mut roles = self.router.routing().clone();
        for key in builder_config::ROUTING_KEYS {
            let set = candidate.get(key);
            if set == self.overrides().get(key) {
                continue;
            }
            if set.is_some() {
                roles.copy_setting(key, effective);
            } else if let Ok(home) =
                self.derive_switch(self.router.home_profile_name(), None, false)
            {
                roles.copy_setting(key, &home.profile.routing);
            }
        }
        Some(roles)
    }

    /// Whether routing has the agent on another profile than the session's
    /// own. A session follows a routed move to another profile
    /// ([`Self::move_to`]), and is then on the agent's profile although the
    /// router is away from home.
    fn agent_is_elsewhere(&self) -> bool {
        self.router.active_profile_name() != self.profile_name
    }

    /// [`Self::switch_agent`] for a change of the session's settings (`/set`,
    /// `/routing`). While a role's target has the agent on another profile than
    /// the session's, the agent stays on the profile it is on: rebuilding it from the session's
    /// own base would put that profile's model name on this profile's server.
    /// The router takes the settings for the session's own profile, and the
    /// agent takes them where it returns to it.
    pub async fn refresh_agent(
        &mut self,
        agent: &mut Agent<Endpoint>,
        profile: Profile,
    ) -> Result<()> {
        if !self.agent_is_elsewhere() {
            return self.switch_agent(agent, profile).await;
        }
        profile.validate_effective()?;
        self.route_utility_for(agent, &profile)?;
        self.router.sync_external_home(&profile);
        Ok(())
    }

    /// Switch the agent to `profile`, built from the session's own base and
    /// overrides, and tell the router which endpoint it is on now. Every
    /// rebuild of the agent from the session's settings goes through here or
    /// [`Self::refresh_agent`], so a setting that moves the endpoint (`/set
    /// base_url=`, `/set api=`, or one added later) is seen by the router,
    /// which compares targets with it, and utility calls follow the
    /// `routing.small` the profile now has.
    pub async fn switch_agent(
        &mut self,
        agent: &mut Agent<Endpoint>,
        profile: Profile,
    ) -> Result<()> {
        let previous = agent
            .utility
            .as_ref()
            .map(|utility| utility.profile.clone());
        self.route_utility_for(agent, &profile)?;
        if let Err(error) = agent.switch_profile(profile).await {
            let _ = agent.route_utility_to(previous);
            return Err(error);
        }
        self.router
            .sync_external_endpoint(&agent.profile.base_url, agent.profile.api);
        // The router keeps the roles of the session's own profile. After a
        // move routing made to another profile (an escalation to the
        // reviewer), the agent is rebuilt on that profile, whose roles are
        // not the session's: taking them would drop the reviewer the move
        // came from, and a second /escalate would find none.
        if !self.router.is_away_from_home() {
            self.router.sync_external_routing(&agent.profile.routing);
        }
        Ok(())
    }

    /// Point the agent's utility calls where `profile`, the session's own as
    /// it will run, routes `routing.small`. Nothing changes when the target
    /// cannot be derived or built.
    fn route_utility_for(&self, agent: &mut Agent<Endpoint>, profile: &Profile) -> Result<()> {
        agent.route_utility_to(self.utility_for(profile)?)
    }

    /// Make `settings` the pipeline of the session's profile after they were
    /// saved: the base profile takes them, a runtime override of the pipeline
    /// no longer applies, and the agent is rebuilt from the session's profile
    /// so its provider and its profile agree. The caller's config was
    /// refreshed by the save that preceded this.
    ///
    /// The agent is rebuilt first, from the state the session would then be
    /// in, so a profile that cannot be applied (a credential that no longer
    /// resolves) leaves the session and the agent as they were. Once the agent
    /// has moved, so does the session; failing to persist the override that
    /// ended is then reported without undoing either.
    pub async fn apply_pipeline(
        &mut self,
        settings: PipelineSettings,
        agent: &mut Agent<Endpoint>,
        store: &mut dyn SessionProfileRepository,
    ) -> Result<()> {
        let mut base = self.stack.base().clone();
        base.pipeline = settings;
        let mut overrides = self.overrides().clone();
        overrides.reset_key("pipeline")?;
        let effective = effective_profile(&base, &overrides, self.session_model())?;
        self.refresh_agent(agent, effective).await?;
        self.stack = self.stack.clone().with_base(base);
        *self.overrides_mut() = overrides;
        self.save_record(store, &agent.session)
            .context("Session overrides could not be saved")
    }

    /// Save the user's ordered multi-model `/review` panel (`profile/model`
    /// entries) to `config.toml`, validating each entry against the latest
    /// profiles on disk so malformed or unknown targets cannot be persisted.
    pub fn save_review_panel(&mut self, entries: Vec<String>) -> Result<Option<String>> {
        let mut deduped = Vec::new();
        for entry in entries {
            let trimmed = entry.trim().to_owned();
            if trimmed.is_empty() {
                continue;
            }
            let Some((profile, model)) = trimmed.split_once('/') else {
                anyhow::bail!("Review panel entry '{trimmed}' must be in the form profile/model");
            };
            let (profile, model) = (profile.trim(), model.trim());
            anyhow::ensure!(
                !profile.is_empty() && !model.is_empty(),
                "Review panel entry '{trimmed}' must be in the form profile/model"
            );
            let normalized = format!("{profile}/{model}");
            if !deduped.iter().any(|existing: &String| {
                existing
                    .split_once('/')
                    .is_some_and(|(ep, em)| ep == profile && em.eq_ignore_ascii_case(model))
            }) {
                deduped.push(normalized);
            }
        }
        let ((), warning) = self.config.update(&self.config_home, None, |latest| {
            for entry in &deduped {
                if let Some((profile, _)) = entry.split_once('/') {
                    anyhow::ensure!(
                        latest.profiles.contains_key(profile),
                        "Review panel entry '{entry}' names unknown profile '{profile}'"
                    );
                }
            }
            latest.review_panel = deduped.clone();
            Ok(())
        })?;
        Ok(warning)
    }
}

/// Insert or remove `[profiles.<name>.models."<model>"]` on `profile`,
/// validating the entry against the profile's API before storing it.
fn apply_model_settings_entry(
    profile: &mut Profile,
    model: &str,
    settings: &ModelSettings,
) -> Result<()> {
    if settings.is_empty() {
        profile.models.remove(model);
    } else {
        settings.validate(model, profile.api)?;
        profile.models.insert(model.to_owned(), settings.clone());
    }
    Ok(())
}

/// Apply `update` to the profile `profile_name` in `config.toml`, refusing
/// when the file's copy is no longer `base_profile` (it changed elsewhere),
/// and give `base_profile` and `config` the result. The value is
/// [`Config::update`]'s warning for a write that may not have reached the disk.
fn persist_profile_update<F>(
    config_home: &Path,
    profile_name: &str,
    config: &mut Config,
    base_profile: &mut Profile,
    mut update: F,
) -> Result<Option<String>>
where
    F: FnMut(&mut Profile) -> Result<()>,
{
    let expected = serde_json::to_value(&*base_profile)?;
    let mut updated = None;
    let ((), warning) = config.update(config_home, None, |latest| {
        let profile = latest
            .profiles
            .get_mut(profile_name)
            .context("Session profile no longer exists")?;
        ensure!(
            serde_json::to_value(&*profile)? == expected,
            "Profile '{profile_name}' in config.toml changed elsewhere; /profile {profile_name} reloads it and keeps your overrides, then save again"
        );
        update(profile)?;
        profile.validate()?;
        updated = Some(profile.clone());
        Ok(())
    })?;
    *base_profile = updated.expect("the update ran");
    Ok(warning)
}
