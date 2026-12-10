use anyhow::{Context, Result};
use builder_gateway::{Gateway, GatewayOptions};
use std::{net::SocketAddr, path::PathBuf};

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("builder-gateway: {error:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let listen: SocketAddr = environment("BUILDER_GATEWAY_LISTEN", "0.0.0.0:8080")
        .parse()
        .context("BUILDER_GATEWAY_LISTEN must be an IP address and port")?;
    let origin = environment("BUILDER_GATEWAY_ORIGIN", "http://127.0.0.1:8080");
    let identity_header = environment("BUILDER_GATEWAY_AUTH_HEADER", "Remote-User");
    let proxy_secret = optional_environment("BUILDER_GATEWAY_PROXY_SECRET");
    let proxy_secret_header = optional_environment("BUILDER_GATEWAY_PROXY_SECRET_HEADER");
    let trusted_proxies = optional_environment("BUILDER_GATEWAY_TRUSTED_PROXIES")
        .into_iter()
        .collect();
    let data = PathBuf::from(environment("BUILDER_GATEWAY_DATA", "/data"));
    let gateway = Gateway::new(GatewayOptions {
        origin,
        identity_header: (identity_header != "none").then_some(identity_header),
        proxy_secret,
        proxy_secret_header,
        trusted_proxies,
        data,
    })?;
    if let Some(warning) = gateway.security_warning() {
        eprintln!("builder-gateway: {warning}");
    }
    let listener = tokio::net::TcpListener::bind(listen).await?;
    eprintln!(
        "Builder Gateway listening on http://{}",
        listener.local_addr()?
    );
    axum::serve(
        listener,
        gateway
            .router()
            .into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await?;
    Ok(())
}

fn environment(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.into())
}

fn optional_environment(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}
