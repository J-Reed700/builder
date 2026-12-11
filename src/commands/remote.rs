use crate::cli::{Cli, RemoteCommand};
use anyhow::{Context, Result};
use builder_config::Config;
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
    crate::commands::config::validate_transient_override_scope(cli)?;
    let mut overrides = cli.profile_overrides()?;
    let config = Config::load(&config_home)?;
    // The host opens the store again for itself.
    if let Ok(mut store) = builder_store::Store::open(&home) {
        builder_app::bootstrap::startup::expire_images(&mut store, &config);
    }
    let gate = builder_config::Gate::read(&cli.workspace, &config.trusted_workspaces)?;
    let (_, resolved) = builder_app::bootstrap::startup::start_profile(
        &config,
        &gate,
        cli.profile.as_deref(),
        &overrides,
    )?;
    if cli.model.is_some() {
        let effective = resolved.profile;
        if let Ok(provider) = Endpoint::new(effective.clone())
            && let Some(canonical) = provider.resolve_model(&effective.model).await
            && canonical != effective.model
        {
            overrides.set_model(&canonical)?;
        }
    }
    let public_origin = match command {
        Some(RemoteCommand::Connect { gateway, .. }) => gateway.clone(),
        None => origin
            .cloned()
            .unwrap_or_else(|| format!("http://{listen}")),
    };
    let remote = builder::remote::RemoteControl::new(builder::remote::RemoteOptions {
        home,
        config_home,
        workspace: cli.workspace.clone(),
        profile: cli.profile.clone(),
        flags: builder_config::TypedFlags {
            flags: overrides,
            ..Default::default()
        },
        approval: cli.approval_mode(),
        max_rounds: cli.max_rounds.map(usize::from),
        origin: public_origin,
    })?;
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
