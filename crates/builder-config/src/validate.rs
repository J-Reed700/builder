//! Checks that a loaded [`Config`] hangs together: every setting that names a
//! profile names one that exists, and what the profiles, aliases and
//! permissions say is valid.
//!
//! [`Config::check_references`] is the gate where an agent starts and follows
//! only what that run reads; [`Config::validate_all`] audits the whole file for
//! `builder config validate`. Both walk the same references.
use super::{Config, EmbeddingBackend, Profile, RoleTarget};
use serde::{Deserialize, Serialize};

/// A setting that names a profile, and the name it gives.
struct Reference<'a> {
    setting: String,
    profile: &'a str,
}

/// How serious a [`ConfigIssue`] is: a warning does not stop a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConfigIssueSeverity {
    Warning,
    Error,
}

/// One finding of [`Config::validate_all`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigIssue {
    pub severity: ConfigIssueSeverity,
    /// The setting the finding is about, such as `profiles.local`.
    pub scope: String,
    pub message: String,
}

/// The profile references of one profile: its routing roles and its fallbacks.
fn profile_references<'a>(
    name: &str,
    profile: &'a Profile,
) -> impl Iterator<Item = Reference<'a>> + use<'a> {
    let routing = profile.routing.targets().filter_map({
        let name = name.to_owned();
        move |(role, target)| {
            Some(Reference {
                setting: format!("profiles.{name}.routing.{role}.profile"),
                profile: target.profile.as_deref()?,
            })
        }
    });
    let fallback = profile.fallback.iter().enumerate().filter_map({
        let name = name.to_owned();
        move |(index, target)| {
            Some(Reference {
                setting: format!("profiles.{name}.fallback[{index}].profile"),
                profile: target.profile.as_deref()?,
            })
        }
    });
    routing.chain(fallback)
}

impl Config {
    /// The profiles memory reads: extraction trims and ignores a blank name,
    /// embedding looks it up as written and only under the remote backend.
    /// Nothing is read while memory is off.
    fn memory_references(&self) -> Vec<Reference<'_>> {
        if !self.memory.enabled {
            return Vec::new();
        }
        let extraction = self
            .memory
            .extraction_profile
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(|profile| Reference {
                setting: "memory.extraction_profile".into(),
                profile,
            });
        let embedding = (self.memory.embedding_backend == EmbeddingBackend::Remote)
            .then_some(self.memory.embedding_profile.as_deref())
            .flatten()
            .map(|profile| Reference {
                setting: "memory.embedding_profile".into(),
                profile,
            });
        extraction.into_iter().chain(embedding).collect()
    }

    fn dangling(&self, reference: &Reference<'_>) -> Option<anyhow::Error> {
        if self.profiles.contains_key(reference.profile) {
            return None;
        }
        let known = self.profiles.keys().cloned().collect::<Vec<_>>().join(", ");
        let (setting, name) = (&reference.setting, reference.profile);
        Some(anyhow::anyhow!(
            "{setting} names unknown profile '{name}'. Add it with `buildog config add {name} --base-url <URL> --model <MODEL>`, or point the setting at one of: {known}"
        ))
    }

    /// Every profile this run will use through a setting must exist. Call it
    /// where an agent starts, with the profile it starts on: only the
    /// references that run follows are checked, so one that nothing reads (an
    /// embedding profile under another backend, the routing of a profile that
    /// is not selected) never blocks it. The error names the setting and how
    /// to fix it.
    pub fn check_references(&self, profile_name: &str) -> anyhow::Result<()> {
        let profile = self.profiles.get(profile_name).ok_or_else(|| {
            let known = self.profiles.keys().cloned().collect::<Vec<_>>().join(", ");
            anyhow::anyhow!(
                "Unknown profile '{profile_name}'. Available profiles: {known}. Use buildog config add."
            )
        })?;
        self.check_profile_references(profile_name, profile)
    }

    /// What an agent starting on `profile`, as it will run, needs from the
    /// rest of the config: every reference it follows resolves. Every agent
    /// start checks this.
    pub fn check_run(&self, profile_name: &str, profile: &Profile) -> anyhow::Result<()> {
        self.check_profile_references(profile_name, profile)
    }

    /// [`Config::check_references`] for a profile as it will run, which is not
    /// the stored one once a project, the session or a flag has changed its
    /// routing.
    pub fn check_profile_references(
        &self,
        profile_name: &str,
        profile: &Profile,
    ) -> anyhow::Result<()> {
        if let Some(error) = profile_references(profile_name, profile)
            .chain(self.memory_references())
            .find_map(|reference| self.dangling(&reference))
        {
            return Err(error);
        }
        // The utility target is used by calls that cannot ask the user, so a
        // target that does not resolve is refused here, not when it is needed.
        profile.resolve_small(profile_name, &self.profiles)?;
        Ok(())
    }

    /// The settings that name `profile`, so that removing it can say what
    /// would be left dangling.
    pub fn references_to(&self, profile: &str) -> Vec<String> {
        let profiles = self
            .profiles
            .iter()
            .flat_map(|(name, own)| profile_references(name, own))
            .chain(self.memory_references());
        let aliases = self.aliases.iter().filter_map(|(alias, target)| {
            let target = RoleTarget::parse(target).ok()?;
            (target.profile.as_deref() == Some(profile)).then(|| format!("aliases.{alias}"))
        });
        let lists = [
            ("favorites", &self.favorites),
            ("review_panel", &self.review_panel),
        ]
        .into_iter()
        .filter(|(_, entries)| {
            entries.iter().any(|entry| {
                entry
                    .split_once('/')
                    .is_some_and(|(name, _)| name.trim() == profile)
            })
        })
        .map(|(setting, _)| setting.to_owned());
        let default = (self.default_profile == profile).then(|| "default_profile".to_owned());
        profiles
            .filter(|reference| reference.profile == profile)
            .map(|reference| reference.setting)
            .chain(aliases)
            .chain(lists)
            .chain(default)
            .collect()
    }

    /// Audit the whole file: everything [`Config::check_references`] follows,
    /// for every profile, plus aliases, favorites, permissions and
    /// the environment variables credentials are read from.
    pub fn validate_all(&self) -> Vec<ConfigIssue> {
        let mut issues = Vec::new();
        let mut report = |severity, scope: String, message: String| {
            issues.push(ConfigIssue {
                severity,
                scope,
                message,
            });
        };
        let error = ConfigIssueSeverity::Error;
        let warning = ConfigIssueSeverity::Warning;

        if !self.profiles.contains_key(&self.default_profile) {
            report(
                error,
                "default_profile".into(),
                format!("Default profile '{}' does not exist", self.default_profile),
            );
        }
        for (name, profile) in &self.profiles {
            let scope = format!("profiles.{name}");
            if let Err(problem) = profile.validate() {
                report(error, scope.clone(), format!("{problem:#}"));
            }
            for reference in profile_references(name, profile) {
                if let Some(problem) = self.dangling(&reference) {
                    report(error, scope.clone(), format!("{problem:#}"));
                }
            }
            let secrets = profile
                .api_key
                .iter()
                .flat_map(|secret| {
                    secret
                        .env_vars()
                        .into_iter()
                        .map(|var| ("api_key".to_owned(), var))
                })
                .chain(profile.headers.iter().flat_map(|(header, secret)| {
                    secret
                        .env_vars()
                        .into_iter()
                        .map(move |var| (format!("headers.{header}"), var))
                }))
                .chain(
                    profile
                        .env_headers
                        .iter()
                        .map(|(header, var)| (format!("env_headers.{header}"), var.as_str())),
                );
            let key_env = profile
                .api_key_env
                .as_deref()
                .map(|env| ("api_key_env".to_owned(), env));
            for (what, var) in key_env.into_iter().chain(secrets) {
                if std::env::var_os(var).is_none() {
                    report(
                        warning,
                        scope.clone(),
                        format!(
                            "Environment variable '{}' ({what}) is not set",
                            super::secret::display_env_name(var)
                        ),
                    );
                }
            }
        }
        for reference in self.memory_references() {
            if let Some(problem) = self.dangling(&reference) {
                report(error, reference.setting.clone(), format!("{problem:#}"));
            }
        }
        for alias in self.aliases.keys() {
            let scope = format!("aliases.{alias}");
            if super::RESERVED_MODEL_WORDS
                .iter()
                .any(|word| word.eq_ignore_ascii_case(alias.trim()))
            {
                report(
                    error,
                    scope.clone(),
                    format!(
                        "Alias name '{alias}' is a word `/model` takes ({}), so the alias could never be asked for",
                        super::RESERVED_MODEL_WORDS.join(", ")
                    ),
                );
            }
            match self.resolve_alias(alias) {
                Err(problem) => report(error, scope, format!("{problem:#}")),
                Ok(Some(target)) => {
                    if let Some(profile) = target.profile.as_deref()
                        && !self.profiles.contains_key(profile)
                    {
                        report(
                            error,
                            scope,
                            format!("Alias '{alias}' names unknown profile '{profile}'"),
                        );
                    }
                }
                Ok(None) => report(
                    error,
                    scope,
                    format!(
                        "Alias name '{alias}' has leading or trailing whitespace, so nothing can ask for it"
                    ),
                ),
            }
        }
        for favorite in &self.favorites {
            match favorite.split_once('/') {
                Some((profile, model))
                    if !profile.trim().is_empty() && !model.trim().is_empty() =>
                {
                    let profile = profile.trim();
                    if !self.profiles.contains_key(profile) {
                        report(
                            error,
                            "favorites".into(),
                            format!("Favorite '{favorite}' names unknown profile '{profile}'"),
                        );
                    }
                }
                _ => report(
                    error,
                    "favorites".into(),
                    format!("Favorite '{favorite}' is not in the form profile/model"),
                ),
            }
        }
        for entry in &self.review_panel {
            match entry.split_once('/') {
                Some((profile, model))
                    if !profile.trim().is_empty() && !model.trim().is_empty() =>
                {
                    if !self.profiles.contains_key(profile.trim()) {
                        report(
                            error,
                            "review_panel".into(),
                            format!(
                                "Review panel entry '{entry}' names unknown profile '{profile}'"
                            ),
                        );
                    }
                }
                _ => report(
                    error,
                    "review_panel".into(),
                    format!("Review panel entry '{entry}' is not in the form profile/model"),
                ),
            }
        }
        if let Err(problem) = self.permissions.validate() {
            report(error, "permissions".into(), format!("{problem:#}"));
        }
        if let Err(problem) = self.sandbox.validate() {
            report(error, "sandbox".into(), format!("{problem:#}"));
        }
        issues
    }
}
