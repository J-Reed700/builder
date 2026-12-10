use anyhow::{Context, Result, ensure};
use builder::{presentation, ui};
use builder_core::{
    config::{Config, Profile, Resolved, Stack},
    store::Store,
};
use builder_provider::{Endpoint, discover_profile_models, models::merge_model_catalog};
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

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run(
    doctor: bool,
    references: Option<&anyhow::Error>,
    home: &Path,
    config_home: &Path,
    workspace: &Path,
    config: &Config,
    (stack, resolved): (&Stack, &Resolved),
    provider: &Endpoint,
    store: &mut Store,
) -> Result<()> {
    let (profile_name, profile) = (stack.name(), &resolved.profile);
    if doctor {
        match references {
            Some(error) => println!(
                "✗ configuration references: {}",
                ui::safe(&format!("{error:#}"))
            ),
            None => println!("✓ configuration valid"),
        }
        println!(
            "✓ durable storage: {}\n✓ profile: {}\n  endpoint: {}",
            home.display(),
            ui::safe(profile_name),
            profile.base_url
        );
        super::config::print_effective(stack, resolved)?;
        let gate = builder_core::config::Gate::read(workspace, &config.trusted_workspaces)?;
        let workspace = Workspace::open(
            workspace,
            &gate,
            config_home,
            WorkspacePolicy::of(stack.config()),
        )?;
        for notice in workspace.notices() {
            println!("! {}", ui::safe(&notice));
        }
        match builder::mcp_bridge::ExtensionRuntime::load(
            Some(config_home),
            workspace.root(),
            workspace.config_trusted(),
        ) {
            Ok(extensions) => {
                let status = extensions.list_status().await;
                if !status.is_empty() {
                    println!("✓ extensions:\n{}", ui::safe(&status.render()));
                }
            }
            Err(error) => {
                println!(
                    "! extensions configuration error: {}",
                    ui::safe(&format!("{error:#}"))
                );
            }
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
    let conformance = builder::doctor::conformance(provider, profile.tools).await;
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
        &builder_core::memory::digest(&conformance_identity),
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
