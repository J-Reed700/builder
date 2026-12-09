use anyhow::{Context, Result, ensure};
use builder::{input::model::format_context_compact, ui};
use builder_core::{config::Profile, store::Store};
use builder_provider::{Endpoint, models::merge_model_catalog};
use std::path::Path;

pub(crate) async fn run(
    doctor: bool,
    home: &Path,
    profile_name: &str,
    profile: &Profile,
    provider: &Endpoint,
    store: &mut Store,
) -> Result<()> {
    if doctor {
        println!(
            "✓ configuration valid\n✓ durable storage: {}\n✓ profile: {}\n  endpoint: {}",
            home.display(),
            ui::safe(profile_name),
            profile.base_url
        );
    }
    let (models_result, gate) = tokio::join!(provider.models(), provider.gate_status());
    let models_json = models_result.context(
        "Model discovery failed. Check the URL (usually ending in /v1), credentials, and whether the server exposes GET /models",
    )?;
    let Some(_) = models_json["data"].as_array() else {
        println!("{}", ui::safe(&serde_json::to_string_pretty(&models_json)?));
        return Ok(());
    };

    let catalog = merge_model_catalog(&models_json, gate);
    if !doctor && catalog.gate.is_none() {
        for entry in &catalog.models {
            println!("{}", ui::safe(&entry.id));
        }
        return Ok(());
    }

    if let Some(gate) = &catalog.gate {
        let active = gate.active_model.as_deref().unwrap_or("none");
        let slots = gate
            .total_slots
            .map_or_else(String::new, |s| format!(" · {s} slots"));
        let ctx = gate
            .per_slot_context
            .map_or_else(String::new, |c| format!(" · {}", format_context_compact(c)));
        let switching = gate
            .switching_to
            .as_deref()
            .map_or_else(String::new, |t| format!(" · switching -> {t}"));
        println!(
            "llama-gate: active {}{switching}{slots}{ctx}",
            ui::safe(active)
        );
    }

    for entry in &catalog.models {
        let mut tags = Vec::new();
        if entry.active {
            tags.push("[loaded]".to_owned());
        }
        if entry.switching {
            tags.push("[switching]".to_owned());
        }
        if entry.id.eq_ignore_ascii_case(&profile.model) {
            tags.push("(current)".to_owned());
        }
        if let Some(ctx) = entry.context_tokens {
            tags.push(format_context_compact(ctx));
        }
        if tags.is_empty() {
            println!("{}", ui::safe(&entry.id));
        } else {
            println!("{}  {}", ui::safe(&entry.id), ui::safe(&tags.join(" ")));
        }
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
