//! The model servers in the user's `config.toml`, for the settings of a client
//! that runs on the user's own computer: list, try, save, remove, and choose
//! the one new chats use.
//!
//! Only the program that embeds the host opens this
//! ([`super::RemoteControl::allow_server_edits`]), as the desktop app does. A
//! host reached from elsewhere keeps its servers to its own command line.
//! Credentials go in and never come out: a listing says which kind a server
//! has, and a saved one is sent only to the server it was saved for.

use super::{Shared, error::ApiError};
use anyhow::{Context, Result, bail, ensure};
use axum::{Json, Router, extract::State, routing::get};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use builder_config::{
    Api, Config, Profile, Secret, all_presets, default_api_key_envs_for_profile, display_env_name,
    find_preset,
};
use builder_provider::{Endpoint, refuse_subscription_token};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use url::Url;

/// Within the client's own limit on a request, so it is told what happened.
const TEST_TIMEOUT: Duration = Duration::from_secs(10);
const AUTHORIZATION: &str = "authorization";

pub(super) fn router() -> Router<Arc<Shared>> {
    Router::new()
        .route("/api/servers", get(list).post(change))
        .route("/api/servers/test", axum::routing::post(test))
}

impl Shared {
    /// Whether a client may see and change the servers. A host started on one
    /// profile (`--profile`) serves that one alone.
    pub(super) fn edits_servers(&self) -> bool {
        self.server_edits.load(Ordering::Relaxed) && self.options.profile.is_none()
    }

    fn check_server_edits(&self) -> Result<(), ApiError> {
        if self.edits_servers() {
            return Ok(());
        }
        Err(ApiError::forbidden(
            "This host's model servers are set on the computer it runs on, with `buildog config`",
        ))
    }
}

/// How a server is signed in to. Everything but `Saved` replaces what was there.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum SignIn {
    /// What the server already has.
    Saved,
    None,
    Key {
        key: String,
    },
    Basic {
        user: String,
        password: String,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerForm {
    name: String,
    /// Change the server of this name; otherwise it must be a new one.
    #[serde(default)]
    existing: bool,
    /// The preset a new server starts from.
    preset: Option<String>,
    api: Api,
    base_url: String,
    model: String,
    sign_in: SignIn,
    /// Every extra header the server is to have, by name. `None` keeps the
    /// saved value.
    #[serde(default)]
    headers: BTreeMap<String, Option<String>>,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Change {
    Save {
        server: ServerForm,
        /// Also use it for new chats.
        #[serde(default)]
        default: bool,
    },
    Remove {
        name: String,
    },
    SetDefault {
        name: String,
    },
}

/// What a listing says about a server's sign-in: its kind, and the variable a
/// key is read from.
#[derive(Serialize, PartialEq, Debug)]
struct SignInView {
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    env: Option<String>,
}

fn authorization(profile: &Profile) -> Option<&Secret> {
    profile
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(AUTHORIZATION))
        .map(|(_, value)| value)
}

fn env_authorization(profile: &Profile) -> Option<(&String, &String)> {
    profile
        .env_headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(AUTHORIZATION))
}

fn sign_in_of(profile: &Profile) -> SignInView {
    let plain = |kind| SignInView { kind, env: None };
    if let Some(value) = authorization(profile) {
        return plain(match value {
            Secret::Literal(text) if text.starts_with("Basic ") => "basic",
            _ => "custom",
        });
    }
    if let Some((_, env)) = env_authorization(profile) {
        return SignInView {
            kind: "env",
            env: Some(display_env_name(env)),
        };
    }
    if profile.api_key.is_some() {
        return plain("key");
    }
    let env = profile.api_key_env.as_deref().or_else(|| {
        default_api_key_envs_for_profile(profile)
            .iter()
            .copied()
            .find(|name| std::env::var_os(name).is_some())
    });
    match env {
        Some(env) => SignInView {
            kind: "env",
            env: Some(display_env_name(env)),
        },
        None => plain("none"),
    }
}

/// The address without what may be secret in it.
fn shown_address(base_url: &str) -> String {
    let Ok(mut url) = Url::parse(base_url.trim()) else {
        return String::new();
    };
    url.set_query(None);
    url.set_fragment(None);
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.as_str().trim_end_matches('/').to_owned()
}

fn listing(config: &Config) -> Value {
    let servers: Vec<Value> = config
        .profiles
        .iter()
        .map(|(name, profile)| {
            let headers: Vec<&String> = profile
                .headers
                .keys()
                .chain(profile.env_headers.keys())
                .filter(|header| !header.eq_ignore_ascii_case(AUTHORIZATION))
                .collect();
            json!({
                "name": name,
                "api": profile.api.as_str(),
                "base_url": shown_address(&profile.base_url),
                "model": profile.model,
                "sign_in": sign_in_of(profile),
                "headers": headers,
                "default": *name == config.default_profile,
                "chat": profile.supports_chat(),
                // Buildog runs this one itself, from a model file.
                "managed": profile.local_server.is_some(),
            })
        })
        .collect();
    let presets: Vec<Value> = all_presets()
        .iter()
        .map(|preset| {
            json!({
                "id": preset.id,
                "name": preset.display_name,
                "api": preset.api.as_str(),
                "base_url": preset.base_url,
                "model": preset.model,
                "local": preset.is_local(),
            })
        })
        .collect();
    json!({ "servers": servers, "presets": presets })
}

/// The address a person means by `models.example.com` or `192.168.1.5:8080`:
/// with a scheme, and with the path every server of this API has.
fn address(api: Api, typed: &str) -> Result<String> {
    let typed = typed.trim();
    ensure!(!typed.is_empty(), "Enter the server's address");
    let full = if typed.contains("://") {
        typed.to_owned()
    } else if builder_config::host::is_local_url(&format!("http://{typed}")) {
        format!("http://{typed}")
    } else {
        format!("https://{typed}")
    };
    let mut url = Url::parse(&full)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
        .context("Enter an address such as https://models.example.com/v1")?;
    if url.path() == "/" {
        url.set_path(match api {
            Api::Gemini => "/v1beta",
            Api::OpenAi | Api::OpenAiResponses | Api::Anthropic => "/v1",
        });
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

fn same_server(a: &str, b: &str) -> bool {
    match (Url::parse(a), Url::parse(b)) {
        (Ok(a), Ok(b)) => a.origin() == b.origin(),
        _ => false,
    }
}

fn credential(value: &str, what: &str) -> Result<Secret> {
    let value = value.trim();
    ensure!(!value.is_empty(), "Enter the {what}");
    refuse_subscription_token(value)?;
    Secret::typed(value)
}

/// The profile `form` describes, on top of the saved one it changes.
fn profile_of(config: &Config, form: &ServerForm) -> Result<Profile> {
    let saved = if form.existing {
        let saved = config
            .profiles
            .get(&form.name)
            .with_context(|| format!("There is no server named '{}'", form.name))?;
        ensure!(
            saved.local_server.is_none(),
            "Buildog runs this server itself. Change it with `buildog local setup`"
        );
        Some(saved)
    } else {
        None
    };
    let mut profile = match (saved, &form.preset) {
        (Some(saved), _) => saved.clone(),
        (None, Some(preset)) => find_preset(preset)
            .with_context(|| format!("There is no preset '{preset}'"))?
            .to_profile(),
        (None, None) => Profile::default(),
    };
    profile.api = form.api;
    profile.base_url = address(form.api, &form.base_url)?;
    // An address left as it was shown stays as it was saved: one without a path
    // is not given the usual one, and a query that was not shown is kept.
    if let Some(saved) = saved {
        let shown = shown_address(&saved.base_url);
        let typed = form.base_url.trim().trim_end_matches('/');
        if !shown.is_empty() && (typed == shown || profile.base_url == shown) {
            profile.base_url = saved.base_url.clone();
        }
    }
    form.model.trim().clone_into(&mut profile.model);

    // A saved credential is never sent to another server than its own, or
    // whoever could change the address here could read it there.
    let moved = saved.is_some_and(|saved| !same_server(&saved.base_url, &profile.base_url));
    let had = |profile: &Profile| profile.api_key.is_some() || profile.api_key_env.is_some();
    let has_auth =
        had(&profile) || authorization(&profile).is_some() || env_authorization(&profile).is_some();
    if moved {
        ensure!(
            !(matches!(form.sign_in, SignIn::Saved) && has_auth),
            "This address is another server, so enter the sign-in for it. A saved one is only sent to the server it was saved for"
        );
        profile.api_key = None;
        profile.api_key_env = None;
        profile.headers.clear();
        profile.env_headers.clear();
    }

    let mut headers = BTreeMap::new();
    let mut env_headers = BTreeMap::new();
    for (name, value) in &form.headers {
        let name = name.trim();
        ensure!(
            !name.eq_ignore_ascii_case(AUTHORIZATION),
            "Choose how to sign in instead of adding an Authorization header"
        );
        match value {
            Some(value) => {
                headers.insert(
                    name.to_owned(),
                    credential(value, &format!("value of the header {name}"))?,
                );
            }
            None => {
                if let Some(value) = profile.headers.get(name) {
                    headers.insert(name.to_owned(), value.clone());
                } else if let Some(env) = profile.env_headers.get(name) {
                    env_headers.insert(name.to_owned(), env.clone());
                } else {
                    bail!("Enter the value of the header {name}");
                }
            }
        }
    }
    let kept = profile
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(AUTHORIZATION))
        .map(|(name, value)| (name.clone(), value.clone()));
    let kept_env = env_authorization(&profile).map(|(name, value)| (name.clone(), value.clone()));
    profile.headers = headers;
    profile.env_headers = env_headers;
    match &form.sign_in {
        SignIn::Saved => {
            profile.headers.extend(kept);
            profile.env_headers.extend(kept_env);
        }
        other => {
            profile.api_key = None;
            profile.api_key_env = None;
            match other {
                SignIn::Key { key } => profile.api_key = Some(credential(key, "API key")?),
                SignIn::Basic { user, password } => {
                    ensure!(
                        !user.is_empty() && !user.contains(':'),
                        "Enter a user name without a colon"
                    );
                    let pair = STANDARD.encode(format!("{user}:{password}"));
                    profile.headers.insert(
                        "Authorization".into(),
                        Secret::Literal(format!("Basic {pair}")),
                    );
                }
                SignIn::Saved | SignIn::None => {}
            }
        }
    }
    Ok(profile)
}

fn apply(config: &mut Config, change: &Change) -> Result<()> {
    match change {
        Change::Save { server, default } => {
            let profile = profile_of(config, server)?;
            let name = if server.existing {
                profile.validate()?;
                config.profiles.insert(server.name.clone(), profile);
                server.name.as_str()
            } else {
                let name = server.name.trim();
                ensure!(!name.is_empty(), "Give the server a name");
                ensure!(
                    !config.profiles.contains_key(name),
                    "There is already a server named '{name}'. Choose another name"
                );
                config.add_profile(name, profile, false)?;
                name
            };
            if *default {
                make_default(config, name)?;
            }
        }
        Change::Remove { name } => {
            ensure!(
                config.profiles.contains_key(name),
                "There is no server named '{name}'"
            );
            ensure!(
                config.default_profile != *name,
                "New chats use '{name}'. Choose another server for them first"
            );
            config.profiles.remove(name);
            let used = config.references_to(name);
            ensure!(
                used.is_empty(),
                "'{name}' is still used by {} in config.toml. Change that first",
                used.join(", ")
            );
        }
        Change::SetDefault { name } => make_default(config, name)?,
    }
    Ok(())
}

fn make_default(config: &mut Config, name: &str) -> Result<()> {
    let (_, profile) = config.profile(Some(name))?;
    ensure!(
        profile.supports_chat(),
        "'{name}' serves embeddings, not chats"
    );
    name.clone_into(&mut config.default_profile);
    Ok(())
}

/// Do blocking work on the config. What it refuses is the form's to correct.
async fn with_config<T: Send + 'static>(
    shared: &Arc<Shared>,
    work: impl FnOnce(&Path) -> Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    shared.check_server_edits()?;
    let home = shared.options.config_home.clone();
    tokio::task::spawn_blocking(move || work(&home))
        .await
        .map_err(|_| ApiError::internal("The settings worker failed"))?
        .map_err(|error| ApiError::bad_request(format!("{error:#}")))
}

async fn list(State(shared): State<Arc<Shared>>) -> Result<Json<Value>, ApiError> {
    with_config(&shared, |home| Ok(Json(listing(&Config::load(home)?)))).await
}

async fn change(
    State(shared): State<Arc<Shared>>,
    Json(change): Json<Change>,
) -> Result<Json<Value>, ApiError> {
    with_config(&shared, move |home| {
        let mut config = Config::default();
        let ((), warning) = config.update(home, None, |latest| apply(latest, &change))?;
        if let Some(warning) = warning {
            eprintln!("{warning}");
        }
        Ok(Json(listing(&config)))
    })
    .await
}

/// Ask the server for its models, with nothing saved.
async fn test(
    State(shared): State<Arc<Shared>>,
    Json(mut form): Json<ServerForm>,
) -> Result<Json<Value>, ApiError> {
    shared.check_server_edits()?;
    let _permit = shared
        .readers
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::transient("The host is busy. Try again in a moment"))?;
    let profile = with_config(&shared, move |home| {
        // It is the server that says which models there are.
        if form.model.trim().is_empty() {
            form.model = "default".into();
        }
        let profile = profile_of(&Config::load(home)?, &form)?;
        profile.validate()?;
        Ok(profile)
    })
    .await?;
    let base_url = shown_address(&profile.base_url);
    let asked = async { Endpoint::new(profile)?.discover_models().await };
    let answer = match tokio::time::timeout(TEST_TIMEOUT, asked).await {
        Ok(Ok(catalog)) => json!({
            "ok": true,
            "base_url": base_url,
            "models": catalog
                .models
                .into_iter()
                .filter(|model| !model.id.trim().is_empty())
                .map(|model| json!({ "id": model.id, "context_window": model.context_tokens }))
                .collect::<Vec<_>>(),
        }),
        Ok(Err(error)) => json!({
            "ok": false,
            "base_url": base_url,
            "error": explained(&format!("{error:#}")),
        }),
        Err(_) => json!({
            "ok": false,
            "base_url": base_url,
            "error": format!("No answer within {} seconds.", TEST_TIMEOUT.as_secs()),
        }),
    };
    Ok(Json(answer))
}

/// The usual failures in words that say what to do, and any other as it is.
fn explained(error: &str) -> String {
    let refused = |code: &str| {
        format!(
            "The server refused the sign-in ({code}). Check the key, or the user name and password."
        )
    };
    if error.contains("(401") {
        refused("401")
    } else if error.contains("(403") {
        refused("403")
    } else if error.contains("(404") {
        "There is no model API at this address (404). Most end in /v1.".into()
    } else if error.contains("onnection refused") {
        "Nothing is running at this address. Start the server, or check the port.".into()
    } else {
        // The advice after the dash is for the command line.
        error.split(" — ").next().unwrap_or(error).to_owned()
    }
}

impl super::RemoteControl {
    /// Let clients see and change the model servers in the user's
    /// `config.toml`. For a host whose only client is on this computer.
    pub fn allow_server_edits(&self) {
        self.shared.server_edits.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(name: &str, base_url: &str, sign_in: SignIn) -> ServerForm {
        ServerForm {
            name: name.into(),
            existing: false,
            preset: None,
            api: Api::OpenAi,
            base_url: base_url.into(),
            model: "m".into(),
            sign_in,
            headers: BTreeMap::new(),
        }
    }

    fn save(config: &mut Config, server: ServerForm) -> Result<()> {
        apply(
            config,
            &Change::Save {
                server,
                default: false,
            },
        )
    }

    fn key(key: &str) -> SignIn {
        SignIn::Key { key: key.into() }
    }

    #[test]
    fn a_typed_address_gets_its_scheme_and_path() {
        for (typed, full) in [
            ("models.example.com", "https://models.example.com/v1"),
            ("models.example.com/v1/", "https://models.example.com/v1"),
            ("192.168.1.5:8080", "http://192.168.1.5:8080/v1"),
            ("localhost:11434", "http://localhost:11434/v1"),
            ("https://x.example/api/v3", "https://x.example/api/v3"),
        ] {
            assert_eq!(address(Api::OpenAi, typed).unwrap(), full, "{typed}");
        }
        assert_eq!(
            address(Api::Gemini, "https://g.example").unwrap(),
            "https://g.example/v1beta"
        );
        for typed in ["", "ftp://x.example", "http://"] {
            assert!(address(Api::OpenAi, typed).is_err(), "{typed}");
        }
    }

    #[test]
    fn a_listing_says_how_a_server_is_signed_in_to_and_never_with_what() {
        let mut config = Config::default();
        save(
            &mut config,
            form("keyed", "https://a.example", key("hush-key")),
        )
        .unwrap();
        let mut basic = form(
            "basic",
            "https://b.example",
            SignIn::Basic {
                user: "me".into(),
                password: "hush-password".into(),
            },
        );
        basic
            .headers
            .insert("X-Tenant".into(), Some("hush-tenant".into()));
        save(&mut config, basic).unwrap();
        config.profiles.get_mut("keyed").unwrap().base_url =
            "https://a.example/v1?token=hush-query".into();
        let text = listing(&config).to_string();
        assert!(!text.contains("hush"), "{text}");
        assert!(
            !text.contains(&STANDARD.encode("me:hush-password")),
            "{text}"
        );
        assert_eq!(sign_in_of(&config.profiles["keyed"]).kind, "key");
        assert_eq!(sign_in_of(&config.profiles["basic"]).kind, "basic");
        assert_eq!(sign_in_of(&config.profiles["local"]).kind, "none");
        assert!(text.contains("X-Tenant"));
    }

    #[test]
    fn an_address_that_was_not_changed_is_saved_as_it_was() {
        let mut config = Config::default();
        save(&mut config, form("root", "https://a.example", key("k"))).unwrap();
        let edit = |base_url: &str| ServerForm {
            existing: true,
            model: "other".into(),
            ..form("root", base_url, SignIn::Saved)
        };
        for root in ["https://a.example", "https://a.example/"] {
            config.profiles.get_mut("root").unwrap().base_url = root.into();
            let shown = shown_address(root);
            save(&mut config, edit(&shown)).unwrap();
            assert_eq!(config.profiles["root"].base_url, root);
            assert_eq!(config.profiles["root"].model, "other");
        }
        save(&mut config, edit("https://a.example/v2")).unwrap();
        assert_eq!(config.profiles["root"].base_url, "https://a.example/v2");
    }

    #[test]
    fn a_saved_credential_stays_with_its_server() {
        let mut config = Config::default();
        let mut first = form("mine", "https://a.example/v1", key("secret"));
        first.headers.insert("X-Tenant".into(), Some("t".into()));
        save(&mut config, first).unwrap();
        let edit = |base_url: &str, sign_in| ServerForm {
            existing: true,
            ..form("mine", base_url, sign_in)
        };

        // Another path of the same server keeps it, and headers left out go.
        save(&mut config, edit("https://a.example/v2", SignIn::Saved)).unwrap();
        assert!(config.profiles["mine"].api_key.is_some());
        assert!(config.profiles["mine"].headers.is_empty());

        for elsewhere in [
            "https://evil.example/v1",
            "http://a.example/v1",
            "https://a.example:8443/v1",
        ] {
            let before = toml::to_string(&config.redacted()).unwrap();
            assert!(save(&mut config, edit(elsewhere, SignIn::Saved)).is_err());
            assert_eq!(toml::to_string(&config.redacted()).unwrap(), before);
        }
        // Nor does a header saved for the old server go along.
        let mut moved = edit("https://b.example/v1", key("other"));
        moved.headers.insert("X-Tenant".into(), None);
        assert!(save(&mut config, moved).is_err());
        save(&mut config, edit("https://b.example/v1", SignIn::None)).unwrap();
        assert!(config.profiles["mine"].api_key.is_none());
    }

    #[test]
    fn a_server_in_use_is_not_removed_and_a_name_is_not_taken_twice() {
        let mut config = Config::default();
        let remove = |name: &str| Change::Remove { name: name.into() };
        let refused = apply(&mut config, &remove("local")).unwrap_err();
        assert!(refused.to_string().contains("New chats use"), "{refused}");
        assert!(
            save(
                &mut config,
                form("local", "https://a.example", SignIn::None)
            )
            .is_err()
        );
        save(&mut config, form("new", "https://a.example", SignIn::None)).unwrap();
        apply(&mut config, &Change::SetDefault { name: "new".into() }).unwrap();
        apply(&mut config, &remove("local")).unwrap();
        assert_eq!(config.profiles.keys().collect::<Vec<_>>(), ["new"]);
    }

    #[test]
    fn a_subscription_token_is_refused_and_not_repeated() {
        let mut config = Config::default();
        let token = "sk-ant-oat01-hush";
        let error = save(
            &mut config,
            form("claude", "https://api.anthropic.com", key(token)),
        )
        .unwrap_err();
        assert!(!format!("{error:#}").contains("hush"));
    }

    #[test]
    fn a_failed_test_says_what_to_do_and_not_what_the_library_said() {
        for (error, said) in [
            (
                "HTTP status client error (401 Unauthorized)",
                "refused the sign-in (401)",
            ),
            (
                "HTTP status client error (403 Forbidden)",
                "refused the sign-in (403)",
            ),
            (
                "HTTP status client error (404 Not Found)",
                "no model API at this address",
            ),
            (
                "tcp connect error: Connection refused (os error 61)",
                "Nothing is running",
            ),
        ] {
            let text = explained(error);
            assert!(text.contains(said), "{text}");
            assert!(!text.contains("client error") && !text.contains("os error"));
        }
        assert_eq!(
            explained("certificate expired — run `buildog doctor`"),
            "certificate expired"
        );
    }

    #[tokio::test]
    async fn only_a_host_that_allows_it_shows_or_changes_servers() {
        use crate::remote::{ApprovalMode, RemoteControl, RemoteOptions};
        use axum::{
            body::{Body, to_bytes},
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;

        let folder = tempfile::tempdir().unwrap();
        let host = |profile: Option<&str>| {
            RemoteControl::new(RemoteOptions {
                home: folder.path().to_path_buf(),
                config_home: folder.path().to_path_buf(),
                workspace: folder.path().to_path_buf(),
                profile: profile.map(Into::into),
                flags: Default::default(),
                approval: ApprovalMode::Ask,
                max_rounds: None,
                origin: "http://127.0.0.1:0".into(),
            })
            .unwrap()
        };
        let ask = async |control: &RemoteControl, path: &str, body: Option<Value>| {
            let request = Request::builder()
                .method(if body.is_some() { "POST" } else { "GET" })
                .uri(path)
                .header("x-buildog-token", control.token())
                .header("origin", "http://127.0.0.1:0")
                .header("content-type", "application/json")
                .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
                .unwrap();
            let response = control.router().oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            (status, String::from_utf8(bytes.to_vec()).unwrap())
        };
        let server = json!({
            "name": "mine", "api": "openai", "base_url": "models.example.com", "model": "m",
            "sign_in": { "kind": "basic", "user": "me", "password": "hush" },
        });
        let save = json!({ "action": "save", "server": server, "default": true });

        let closed = host(None);
        let one_profile = host(Some("local"));
        one_profile.allow_server_edits();
        for control in [&closed, &one_profile] {
            for (path, body) in [
                ("/api/servers", None),
                ("/api/servers", Some(save.clone())),
                ("/api/servers/test", Some(server.clone())),
            ] {
                let (status, _) = ask(control, path, body).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
            }
        }
        assert!(!folder.path().join("config.toml").exists());

        let open = host(None);
        open.allow_server_edits();
        let (status, text) = ask(&open, "/api/servers", Some(save.clone())).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(!text.contains("hush"), "{text}");
        let saved = Config::load(folder.path()).unwrap();
        assert_eq!(saved.default_profile, "mine");
        assert_eq!(
            saved.profiles["mine"].base_url,
            "https://models.example.com/v1"
        );
        // The name is taken now, which is the form's to correct.
        let (status, text) = ask(&open, "/api/servers", Some(save)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
        let (_, text) = ask(&open, "/api/profiles", None).await;
        assert!(text.contains("\"edits_servers\":true"), "{text}");
    }

    #[test]
    fn env_authorization_header_stays_editable_and_never_moves_servers() {
        let mut config = Config::default();
        save(
            &mut config,
            form("proxied", "https://a.example/v1", SignIn::None),
        )
        .unwrap();
        let profile = config.profiles.get_mut("proxied").unwrap();
        profile
            .env_headers
            .insert("Authorization".into(), "GATE_AUTH_HEADER".into());
        profile
            .env_headers
            .insert("X-Tenant".into(), "GATE_TENANT".into());

        // Listing reports the env Authorization as sign-in, not an extra header.
        let view = listing(&config);
        let listed = view["servers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == "proxied")
            .unwrap();
        assert_eq!(listed["sign_in"]["kind"], "env");
        assert_eq!(listed["sign_in"]["env"], "GATE_AUTH_HEADER");
        assert_eq!(listed["headers"], json!(["X-Tenant"]));

        // Editing the model or path keeps both env_headers entries intact.
        let mut edit = ServerForm {
            existing: true,
            ..form("proxied", "https://a.example/v2", SignIn::Saved)
        };
        edit.headers.insert("X-Tenant".into(), None);
        save(&mut config, edit).unwrap();
        assert_eq!(
            config.profiles["proxied"]
                .env_headers
                .get("Authorization")
                .map(String::as_str),
            Some("GATE_AUTH_HEADER")
        );
        assert_eq!(
            config.profiles["proxied"]
                .env_headers
                .get("X-Tenant")
                .map(String::as_str),
            Some("GATE_TENANT")
        );

        // Moving to another origin refuses SignIn::Saved, and clearing drops it.
        let moved_saved = ServerForm {
            existing: true,
            ..form("proxied", "https://evil.example/v1", SignIn::Saved)
        };
        assert!(save(&mut config, moved_saved).is_err());

        let replaced = ServerForm {
            existing: true,
            ..form("proxied", "https://a.example/v2", SignIn::None)
        };
        save(&mut config, replaced).unwrap();
        assert!(
            !config.profiles["proxied"]
                .env_headers
                .contains_key("Authorization")
        );
    }
}
