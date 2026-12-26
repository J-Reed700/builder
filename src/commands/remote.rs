use crate::cli::{Cli, RemoteCommand};
use anyhow::{Context, Result};
use builder_config::{Config, ProfileOverrides, TypedFlags};
use builder_provider::Endpoint;
use std::{net::SocketAddr, path::PathBuf};

pub(crate) async fn run(
    cli: &Cli,
    command: Option<&RemoteCommand>,
    listen: SocketAddr,
    origin: Option<&String>,
    home: PathBuf,
    config_home: PathBuf,
) -> Result<()> {
    let public_origin = match command {
        Some(RemoteCommand::Connect { gateway, .. }) => gateway.clone(),
        None => origin
            .cloned()
            .unwrap_or_else(|| format!("http://{listen}")),
    };
    let options = build_remote_options(cli, public_origin, home, config_home).await?;
    let remote = builder::remote::RemoteControl::new(options)?;
    match command {
        Some(RemoteCommand::Connect {
            gateway,
            code,
            pair_only,
        }) => {
            eprintln!("Workspace root: {}", remote.workspace().display());
            let credential_home = remote
                .token_path()
                .parent()
                .context("Remote token path has no parent directory")?
                .to_owned();
            let result = tokio::select! {
                result = builder::remote::connection::serve(
                    &remote,
                    builder::remote::connection::ConnectOptions {
                        gateway: gateway.clone(),
                        code: code.clone(),
                        home: credential_home,
                        pair_only: *pair_only,
                    },
                ) => result,
                _ = tokio::signal::ctrl_c() => Ok(()),
            };
            remote.shutdown().await;
            result?;
        }
        None => {
            let listener = tokio::net::TcpListener::bind(listen).await?;
            eprintln!(
                "Remote control: http://{}\nWorkspace root: {}\nToken file: {}\nKeep this process running. Use HTTPS at your public reverse proxy.",
                listener.local_addr()?,
                remote.workspace().display(),
                remote.token_path().display()
            );
            axum::serve(listener, remote.router())
                .with_graceful_shutdown(async {
                    let _ = tokio::signal::ctrl_c().await;
                })
                .await?;
            remote.shutdown().await;
        }
    }
    Ok(())
}

async fn build_remote_options(
    cli: &Cli,
    public_origin: String,
    home: PathBuf,
    config_home: PathBuf,
) -> Result<builder::remote::RemoteOptions> {
    crate::commands::config::validate_transient_override_scope(cli)?;
    let config = Config::load(&config_home)?;
    // The host opens the store again for itself.
    if let Ok(mut store) = builder_store::Store::open(&home) {
        builder_app::bootstrap::startup::expire_images(&mut store, &config);
    }
    let gate = builder_config::Gate::read(&cli.workspace, &config.trusted_workspaces)?;
    let (served, served_notice) =
        crate::commands::config::served_for_start(&config, &gate, cli, None).await;
    if let Some(said) = served_notice {
        eprintln!("{said}");
    }
    let (default_stack, _) =
        builder_app::bootstrap::startup::open_stack(&config, &gate, cli.profile.as_deref())?;
    let (stack, notice, mut overrides) =
        crate::commands::config::open_selected_stack(&config, &gate, cli, None, &served)?;
    if let Some(said) = notice {
        eprintln!("{}", builder::terminal::ui::safe(&said));
    }
    let resolved = stack.resolve(ProfileOverrides::default(), &overrides)?;
    stack.config().check_run(stack.name(), &resolved.profile)?;
    if cli.model.is_some() {
        let effective = resolved.profile;
        if let Ok(provider) = Endpoint::new(effective.clone())
            && let Some(canonical) = provider.resolve_model(&effective.model).await
            && canonical != effective.model
        {
            overrides.set_model(&canonical)?;
        }
    }
    let profile = if cli.profile.is_some() || stack.name() != default_stack.name() {
        Some(stack.name().to_owned())
    } else {
        None
    };
    let flags = TypedFlags::for_stack(overrides, &stack);
    Ok(builder::remote::RemoteOptions {
        home,
        config_home,
        workspace: cli.workspace.clone(),
        profile,
        flags,
        approval: cli.approval_mode(),
        max_rounds: cli.max_rounds.map(usize::from),
        origin: public_origin,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, routing::get};
    use clap::Parser;
    use serde_json::json;

    #[tokio::test]
    async fn remote_model_flag_applies_to_selected_profile_and_canonicalizes_requested_model() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let app = Router::new()
                .route(
                    "/v1/models/qwen3-32b",
                    get(|| async { Json(json!({"id": "qwen3-32b-instruct", "object": "model"})) }),
                )
                .route(
                    "/v1/models/default-other-model",
                    get(|| async {
                        Json(json!({"id": "wrong-default-canonical", "object": "model"}))
                    }),
                );
            let _ = axum::serve(listener, app).await;
        });

        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.profiles.get_mut("local").unwrap().base_url = format!("http://{addr}/v1");
        config.profiles.get_mut("local").unwrap().model = "default-other-model".into();
        let mut cloud = config.profiles["local"].clone();
        cloud.base_url = "https://api.example.com/v1".into();
        cloud.model = "cloud-default".into();
        config.profiles.insert("cloud".into(), cloud);
        config.save(home.path()).unwrap();

        // `--model` on the default profile sets and canonicalizes the requested model
        // (not the default profile's model).
        let cli = Cli::try_parse_from([
            "builder",
            "--workspace",
            workspace.path().to_str().unwrap(),
            "--model",
            "qwen3-32b",
            "remote",
        ])
        .unwrap();
        let options = build_remote_options(
            &cli,
            "http://127.0.0.1:7432".into(),
            home.path().to_path_buf(),
            home.path().to_path_buf(),
        )
        .await
        .unwrap();
        assert!(options.profile.is_none());
        let resolved = builder_config::Stack::open(&config, &[], Some("local"))
            .unwrap()
            .resolve(
                ProfileOverrides::default(),
                &options.flags.applied_on(&options.flags.on, "").unwrap().0,
            )
            .unwrap();
        assert_eq!(resolved.profile.model, "qwen3-32b-instruct");

        // `--model <profile>/<model>` selects that profile and pins flags to it.
        let cli_cross = Cli::try_parse_from([
            "builder",
            "--workspace",
            workspace.path().to_str().unwrap(),
            "--model",
            "cloud/cloud-custom",
            "remote",
        ])
        .unwrap();
        let cross = build_remote_options(
            &cli_cross,
            "http://127.0.0.1:7432".into(),
            home.path().to_path_buf(),
            home.path().to_path_buf(),
        )
        .await
        .unwrap();
        assert_eq!(cross.profile.as_deref(), Some("cloud"));
        let cloud_stack = builder_config::Stack::open(&config, &[], Some("cloud")).unwrap();
        assert_eq!(cross.flags.on, cloud_stack.endpoint_id());
        let cloud_resolved = cloud_stack
            .resolve(
                ProfileOverrides::default(),
                &cross
                    .flags
                    .applied_on(&cloud_stack.endpoint_id(), "")
                    .unwrap()
                    .0,
            )
            .unwrap();
        assert_eq!(cloud_resolved.profile.model, "cloud-custom");
        assert!(builder::remote::RemoteControl::new(cross).is_ok());

        // `--profile cloud --model local/qwen3-32b` moves to `local`, pins
        // `profile` and `flags.on` to `local`, and preserves the model override.
        let cli_override_profile = Cli::try_parse_from([
            "builder",
            "--workspace",
            workspace.path().to_str().unwrap(),
            "--profile",
            "cloud",
            "--model",
            "local/qwen3-32b",
            "remote",
        ])
        .unwrap();
        let moved = build_remote_options(
            &cli_override_profile,
            "http://127.0.0.1:7432".into(),
            home.path().to_path_buf(),
            home.path().to_path_buf(),
        )
        .await
        .unwrap();
        assert_eq!(moved.profile.as_deref(), Some("local"));
        let local_stack = builder_config::Stack::open(&config, &[], Some("local")).unwrap();
        assert_eq!(moved.flags.on, local_stack.endpoint_id());
        let moved_resolved = local_stack
            .resolve(
                ProfileOverrides::default(),
                &moved
                    .flags
                    .applied_on(&local_stack.endpoint_id(), "")
                    .unwrap()
                    .0,
            )
            .unwrap();
        assert_eq!(moved_resolved.profile.model, "qwen3-32b-instruct");
        assert!(builder::remote::RemoteControl::new(moved).is_ok());

        server.abort();
    }
}
