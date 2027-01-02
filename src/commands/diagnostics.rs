use anyhow::{Context, Result, ensure};
use builder::{presentation, terminal::ui};
use builder_app::{
    agent::mcp_bridge::ExtensionStatus,
    diagnostics::doctor::{Check, CheckStatus},
};
use builder_config::{Gate, LocalServerConfig, Profile, Resolved, Stack, TrustedWorkspace};
use builder_core::domain::image::ImageRepository;
use builder_provider::{
    Endpoint, discover_profile_models,
    local_server::{self, DaemonStatus, LaunchSpec, LocalServerManager},
    merge_model_catalog,
};
use builder_store::Store;
use builder_tools::{Workspace, WorkspacePolicy};
use std::path::Path;

/// `builder models --all`: what every chat profile's server serves, one line
/// per `profile/model`. The active profile is asked as the session would run
/// it, with the flags and project settings in force.
pub(crate) async fn list_all(stack: &Stack, resolved: &Resolved) -> Result<()> {
    let profiles: Vec<(&str, &Profile)> = stack
        .config()
        .profiles
        .iter()
        .map(|(name, profile)| {
            let profile = if name == stack.name() {
                &resolved.profile
            } else {
                profile
            };
            (name.as_str(), profile)
        })
        .filter(|(_, profile)| profile.supports_chat())
        .collect();
    let catalog = discover_profile_models(&profiles).await;
    for warning in &catalog.warnings {
        eprintln!("! {}", ui::safe(warning));
    }
    for entry in &catalog.models {
        let current = entry.profile == stack.name() && entry.model == resolved.profile.model;
        let badges = presentation::format_model_badges(
            entry.active,
            entry.switching,
            current,
            entry.context_tokens,
        );
        let line = format!(
            "{}/{}  {badges}",
            ui::safe(&entry.profile),
            ui::safe(&entry.model)
        );
        println!("{}", line.trim_end());
    }
    Ok(())
}

/// Where a profile's API key comes from, for `doctor`: never the key, and a
/// variable name only through the one display function. A profile with no
/// key of its own reads its vendor's variables when its host is the vendor's
/// own, so a profile pointed at a gateway says it has none.
pub(crate) fn credential_source(profile: &builder_config::Profile) -> String {
    use builder_config::{default_api_key_envs_for_profile, display_env_name};
    if profile.local_server.is_some() {
        return "ephemeral local bearer token (LLAMA_API_KEY)".into();
    }
    if profile.api_key.is_some() {
        return "a key stored in config.toml".into();
    }
    if let Some(var) = &profile.api_key_env {
        return format!("environment variable {}", display_env_name(var));
    }
    match default_api_key_envs_for_profile(profile) {
        [] => "none (the profile names no key and its host is not a vendor's own)".into(),
        vars => format!("the first set of {}", vars.join(", ")),
    }
}

/// A warning for each `trusted_workspaces` entry that is a bare path. A path
/// entry trusts whatever is at that path, now or after the directory is deleted
/// and another repository put there, and whatever its gated files become.
/// `builder trust` writes a pin instead, which a changed file or a different
/// repository does not match.
fn bare_trust_warnings(trusted: &[TrustedWorkspace]) -> Vec<String> {
    trusted
        .iter()
        .filter_map(|entry| match entry {
            TrustedWorkspace::Path(path) => Some(format!(
                "trusted_workspaces lists `{}` as a bare path, which trusts whatever is there later; run `buildog trust` in it to replace the entry with a pin",
                path.display()
            )),
            TrustedWorkspace::Pinned { .. } => None,
        })
        .collect()
}

/// The doctor's line about stored pictures: how many, how much space, and how
/// long an unused one is kept.
fn image_storage_line(count: usize, bytes: u64, retention_days: u32) -> String {
    let kept = match retention_days {
        0 => "kept forever".to_owned(),
        1 => "kept 1 day after last use".to_owned(),
        days => format!("kept {days} days after last use"),
    };
    format!(
        "✓ images: {count} stored, {:.1} MiB, {kept}",
        bytes as f64 / (1024.0 * 1024.0)
    )
}

/// What `builder doctor` prints for `check`. The report keeps only data (and
/// leaves the host's paths and the endpoint URL out of its details, as it is
/// shown to remote clients too), so the host's own values come in here. A
/// check the extension listing or another line already covers (an MCP server,
/// the skill warnings) has none.
fn terminal_line(
    check: &Check,
    home: &Path,
    endpoint: &str,
    extensions: Option<&ExtensionStatus>,
) -> Option<String> {
    let detail = ui::safe(&check.detail);
    Some(match (check.name.as_str(), check.status) {
        ("configuration", CheckStatus::Ok) => format!("✓ configuration {detail}"),
        ("configuration", _) => format!("✗ configuration {detail}"),
        ("durable storage", _) => format!(
            "✓ durable storage: {}",
            ui::safe(&home.display().to_string())
        ),
        ("profile", _) => format!("✓ profile: {detail}"),
        ("endpoint", _) => format!("  endpoint: {}", ui::safe(endpoint)),
        ("workspace notice", _) => format!("! {detail}"),
        ("extensions", CheckStatus::Fail) => format!("! extensions {detail}"),
        ("extensions", status) => format!(
            "{} extensions:\n{}",
            if status == CheckStatus::Ok {
                "✓"
            } else {
                "!"
            },
            ui::safe(&extensions.map(ExtensionStatus::render).unwrap_or_default())
        ),
        _ => return None,
    })
}

/// Print the files a managed local server needs, and return whether they are
/// all there.
fn print_local_files(local: &LocalServerConfig, home: &Path) -> bool {
    let mut ok = true;
    match local_server::resolve_binary(local.binary.as_deref(), Some(home)) {
        Ok(binary) => println!(
            "  local binary: {}",
            ui::safe(&binary.display().to_string())
        ),
        Err(error) => {
            println!("✗ local binary: {}", ui::safe(&format!("{error:#}")));
            ok = false;
        }
    }
    let files = [
        ("model", Some(&local.model_path)),
        ("vision", local.mmproj_path.as_ref()),
    ];
    for (what, path) in files {
        let Some(path) = path.map(|path| local_server::expand_tilde(path)) else {
            continue;
        };
        let shown = ui::safe(&path.display().to_string());
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() => {
                let gib = meta.len() as f64 / (1024.0 * 1024.0 * 1024.0);
                println!("  local {what}: {shown} ({gib:.2} GiB)");
            }
            _ => {
                println!("✗ local {what} missing: {shown}");
                ok = false;
            }
        }
    }
    ok
}

/// Why `profile`'s managed local server cannot be asked anything, or `None`
/// when it is up.
async fn stopped_local_server(profile: &Profile, home: &Path) -> Result<Option<String>> {
    let manager = LocalServerManager::new(home.to_owned());
    if let Ok(spec) = LaunchSpec::from_profile(profile, Some(home))
        && manager.attach(&spec).await.is_some()
    {
        return Ok(None);
    }
    Ok(Some(match manager.status().await? {
        DaemonStatus::Stopped | DaemonStatus::Stale { .. } => {
            "stopped; it starts with the next session".into()
        }
        DaemonStatus::Starting { model_alias, .. } => {
            format!("loading '{model_alias}'; try again when it is ready")
        }
        DaemonStatus::Unresponsive { .. } => {
            "running, but it does not answer; `buildog local stop` stops it".into()
        }
        DaemonStatus::Running {
            model_alias,
            in_use,
            ..
        } => {
            let then = if in_use {
                "a Buildog session is using it, so this profile's cannot start until that session closes"
            } else {
                "no session is using it, so the next session replaces it with this profile's"
            };
            format!("running '{model_alias}' as another profile or other settings have it; {then}")
        }
    }))
}

/// What `builder models` and `builder doctor` look at.
pub(crate) struct Diagnosis<'a> {
    /// `doctor` runs the checks and the probes; `models` only lists.
    pub(crate) doctor: bool,
    /// Why the profile's references do not resolve, if they do not.
    pub(crate) references: Option<&'a anyhow::Error>,
    pub(crate) home: &'a Path,
    pub(crate) config_home: &'a Path,
    pub(crate) gate: &'a Gate,
    pub(crate) stack: &'a Stack,
    pub(crate) resolved: &'a Resolved,
}

pub(crate) async fn run(
    diagnosis: Diagnosis<'_>,
    provider: &Endpoint,
    store: &mut Store,
) -> Result<()> {
    let Diagnosis {
        doctor,
        references,
        home,
        config_home,
        gate,
        stack,
        resolved,
    } = diagnosis;
    let (profile_name, profile) = (stack.name(), &resolved.profile);
    let mut local_files_ok = true;
    if doctor {
        let workspace = Workspace::open(
            gate.root(),
            gate,
            config_home,
            WorkspacePolicy::of(stack.config()),
        )?;
        let report = builder_app::diagnostics::doctor::static_checks(
            builder_app::diagnostics::doctor::StaticChecks {
                references,
                profile_name,
                workspace: &workspace,
                config_home,
                connect_mcp: true,
            },
        )
        .await;
        let endpoint = match &profile.local_server {
            Some(_) => "a local llama-server that Buildog manages",
            None => &profile.base_url,
        };
        for check in &report.checks {
            if let Some(line) = terminal_line(check, home, endpoint, report.extensions.as_ref()) {
                println!("{line}");
            }
            if check.name == "durable storage" {
                let (count, bytes) = store.image_usage()?;
                println!(
                    "{}",
                    image_storage_line(count, bytes, stack.config().image_retention_days)
                );
            }
            // The effective settings belong right under the profile.
            if check.name == "endpoint" {
                if let Some(local) = &profile.local_server {
                    local_files_ok = print_local_files(local, home);
                }
                println!("  credential: {}", ui::safe(&credential_source(profile)));
                super::config::print_effective(stack, resolved)?;
            }
        }
        for warning in bare_trust_warnings(&stack.config().trusted_workspaces) {
            println!("! {}", ui::safe(&warning));
        }
    }
    if profile.local_server.is_some() {
        ensure!(
            local_files_ok,
            "doctor found a problem; see the lines marked ✗ above"
        );
        if let Some(stopped) = stopped_local_server(profile, home).await? {
            // Neither command loads a model that takes gigabytes and minutes.
            if doctor {
                println!("  local server: {}", ui::safe(&stopped));
            } else {
                eprintln!("The local llama-server is {}.", ui::safe(&stopped));
                println!("{}", ui::safe(&profile.model));
            }
            return Ok(());
        }
    }
    let (models_result, gate) = tokio::join!(provider.models(), provider.gate_status());
    let models_json = models_result.context(
        "Model discovery failed. Check the URL (usually ending in /v1), credentials, and whether the server exposes GET /models",
    )?;
    if !models_json["data"].is_array() {
        println!("{}", ui::safe(&serde_json::to_string_pretty(&models_json)?));
        return Ok(());
    }

    let catalog = merge_model_catalog(&models_json, gate);
    if !doctor && catalog.gate.is_none() {
        for entry in &catalog.models {
            println!("{}", ui::safe(&entry.id));
        }
        return Ok(());
    }

    if let Some(gate) = &catalog.gate {
        println!("{}", ui::safe(&presentation::format_gate_status_line(gate)));
    }

    for entry in &catalog.models {
        println!(
            "{}",
            ui::safe(&presentation::format_model_entry_line(
                entry,
                &profile.model
            ))
        );
    }
    if !doctor {
        return Ok(());
    }

    let advertised = catalog
        .models
        .iter()
        .any(|entry| entry.id.eq_ignore_ascii_case(&profile.model))
        || provider.resolve_model(&profile.model).await.is_some();
    if advertised {
        println!("✓ configured model is advertised");
    } else {
        println!(
            "! configured model '{}' was not advertised; verify its ID",
            ui::safe(&profile.model)
        );
    }
    println!("Running active generation, JSON, and tool-call probes…");
    let conformance = builder_app::diagnostics::doctor::conformance(provider, profile.tools).await;
    let conformance_value = serde_json::to_value(&conformance)?;
    let conformance_identity = serde_json::to_vec(&(
        &profile.base_url,
        &profile.model,
        profile.stream,
        profile.stream_usage,
        profile.tools,
        profile.context_tokens,
        profile.max_output_tokens,
        profile.max_attempts,
        profile.connect_timeout_secs,
        profile.idle_timeout_secs,
        profile.request_timeout_secs,
        &profile.completion,
    ))?;
    store.save_provider_conformance(
        &builder_core::domain::memory::digest(&conformance_identity),
        profile_name,
        &profile.base_url,
        &profile.model,
        &conformance_value,
    )?;
    println!(
        "Active conformance (saved by endpoint/model fingerprint):\n{}",
        ui::safe(&serde_json::to_string_pretty(&conformance_value)?)
    );
    let failures = conformance.required_failures(profile.tools, profile.pipeline.parallel_tools);
    ensure!(
        failures.is_empty(),
        "Required provider conformance probes failed: {}",
        failures.join(", ")
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_config::{Api, Profile, find_preset};

    #[test]
    fn the_doctor_says_how_many_pictures_are_kept_and_for_how_long() {
        let mib = 1024 * 1024;
        assert_eq!(
            image_storage_line(42, 31 * mib + mib / 5, 30),
            "✓ images: 42 stored, 31.2 MiB, kept 30 days after last use"
        );
        assert!(image_storage_line(0, 0, 0).ends_with("0.0 MiB, kept forever"));
        assert!(image_storage_line(1, mib, 1).ends_with("kept 1 day after last use"));
    }

    #[test]
    fn the_doctor_prints_the_hosts_own_values_the_report_leaves_out() {
        let check = |name: &str, status, detail: &str| Check {
            name: name.into(),
            status,
            detail: detail.into(),
        };
        let line = |check: &Check| {
            terminal_line(check, Path::new("/home/me/.buildog"), "http://h/v1", None)
        };
        assert_eq!(
            line(&check("configuration", CheckStatus::Ok, "valid")).as_deref(),
            Some("✓ configuration valid")
        );
        assert_eq!(
            line(&check("configuration", CheckStatus::Fail, "references: x")).as_deref(),
            Some("✗ configuration references: x")
        );
        assert_eq!(
            line(&check("durable storage", CheckStatus::Ok, "available")).as_deref(),
            Some("✓ durable storage: /home/me/.buildog")
        );
        assert_eq!(
            line(&check("endpoint", CheckStatus::Ok, "configured")).as_deref(),
            Some("  endpoint: http://h/v1")
        );
        assert_eq!(
            line(&check("workspace notice", CheckStatus::Warn, "careful")).as_deref(),
            Some("! careful")
        );
        assert_eq!(
            line(&check(
                "extensions",
                CheckStatus::Fail,
                "configuration error: x"
            ))
            .as_deref(),
            Some("! extensions configuration error: x")
        );
        // The extension listing already shows each server and the skill
        // warnings, so their checks print no line, not an empty one.
        assert_eq!(
            line(&check("mcp server files", CheckStatus::Ok, "idle")),
            None
        );
        assert_eq!(
            line(&check("skills", CheckStatus::Warn, "1 skill warnings")),
            None
        );
    }

    #[test]
    fn doctor_warns_about_a_bare_trust_path_and_not_a_pin() {
        let bare = TrustedWorkspace::Path("/work/repo".into());
        let warnings = bare_trust_warnings(&[bare]);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("/work/repo") && warnings[0].contains("buildog trust"));
        let pinned = TrustedWorkspace::Pinned {
            path: "/work/repo".into(),
            fingerprint: "abc".into(),
            files: Default::default(),
        };
        assert!(bare_trust_warnings(&[pinned]).is_empty());
    }

    #[test]
    fn doctor_names_where_the_key_comes_from_and_never_the_key() {
        let preset = find_preset("anthropic").unwrap().to_profile();
        assert_eq!(
            credential_source(&preset),
            "the first set of ANTHROPIC_API_KEY"
        );
        let gateway = Profile {
            base_url: "https://gateway.corp.example/v1".into(),
            ..preset.clone()
        };
        assert!(credential_source(&gateway).starts_with("none"));
        let named = Profile {
            api_key_env: Some("sk_live_SECRET0123456789".into()),
            api: Api::Anthropic,
            ..preset
        };
        let shown = credential_source(&named);
        assert!(!shown.contains("SECRET"), "{shown}");
    }

    #[test]
    fn doctor_sanitizes_home_and_endpoint_escape_sequences() {
        let dirty_home = Path::new("/tmp/builder-\u{1b}[31mred\u{1b}[0m");
        let dirty_endpoint = "https://host.example/v1\u{1b}]0;pwned\u{7}";
        let storage_check = Check {
            name: "durable storage".into(),
            status: CheckStatus::Ok,
            detail: "available".into(),
        };
        let endpoint_check = Check {
            name: "endpoint".into(),
            status: CheckStatus::Ok,
            detail: "configured".into(),
        };
        let storage_line = terminal_line(&storage_check, dirty_home, dirty_endpoint, None).unwrap();
        let endpoint_line =
            terminal_line(&endpoint_check, dirty_home, dirty_endpoint, None).unwrap();
        assert!(!storage_line.contains('\u{1b}'), "{storage_line:?}");
        assert!(!endpoint_line.contains('\u{1b}'), "{endpoint_line:?}");
    }
}
