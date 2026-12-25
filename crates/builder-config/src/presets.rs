//! Built-in provider presets, and which credential variables each official
//! vendor host may be sent without the profile naming one.
use super::{ANTHROPIC_BASE_URL, Api, Profile, host};
use url::Url;

/// A ready-made profile for a local or hosted LLM provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderPreset {
    pub id: &'static str,
    /// Other spellings [`find_preset`] accepts.
    pub aliases: &'static [&'static str],
    pub display_name: &'static str,
    pub api: Api,
    pub base_url: &'static str,
    pub model: &'static str,
    /// The window to assume; `None` for a server that reports its own.
    pub context_tokens: Option<usize>,
    pub max_output_tokens: usize,
    pub description: &'static str,
}

impl ProviderPreset {
    /// The preset as a [`Profile`]; everything it does not set is the default.
    pub fn to_profile(&self) -> Profile {
        Profile {
            api: self.api,
            base_url: self.base_url.to_owned(),
            model: self.model.to_owned(),
            context_tokens: self.context_tokens,
            max_output_tokens: self.max_output_tokens,
            ..Profile::default()
        }
    }

    /// The variables a profile made from this preset reads its key from when
    /// it names none: the official vendor's own (see
    /// [`default_api_key_envs_for_profile`]), the one table. A preset never
    /// pins one of them as `api_key_env`, which would hide the others
    /// (`GOOGLE_API_KEY` beside `GEMINI_API_KEY`).
    pub fn credential_envs(&self) -> &'static [&'static str] {
        default_api_key_envs_for_profile(&self.to_profile())
    }

    /// Whether the server runs on this machine or its own network.
    pub fn is_local(&self) -> bool {
        host::is_local_url(self.base_url)
    }
}

const PRESETS: &[ProviderPreset] = &[
    ProviderPreset {
        id: "openai",
        aliases: &[],
        display_name: "OpenAI",
        api: Api::OpenAi,
        base_url: "https://api.openai.com/v1",
        model: "gpt-4.1",
        context_tokens: Some(128_000),
        max_output_tokens: 16_384,
        description: "OpenAI Chat Completions API (GPT-4.1, GPT-4o)",
    },
    ProviderPreset {
        id: "openai-responses",
        aliases: &["responses", "openai_responses"],
        display_name: "OpenAI Responses",
        api: Api::OpenAiResponses,
        base_url: "https://api.openai.com/v1",
        model: "o3",
        context_tokens: Some(200_000),
        max_output_tokens: 32_768,
        description: "OpenAI Responses API (o3, GPT-5)",
    },
    ProviderPreset {
        id: "anthropic",
        aliases: &["claude"],
        display_name: "Anthropic Claude",
        api: Api::Anthropic,
        base_url: ANTHROPIC_BASE_URL,
        model: "claude-sonnet-4-5",
        context_tokens: Some(200_000),
        max_output_tokens: 16_384,
        description: "Anthropic Messages API (API key)",
    },
    ProviderPreset {
        id: "gemini",
        aliases: &["google", "google-gemini"],
        display_name: "Google Gemini",
        api: Api::Gemini,
        base_url: "https://generativelanguage.googleapis.com/v1beta",
        model: "gemini-2.5-pro",
        context_tokens: Some(1_000_000),
        max_output_tokens: 32_768,
        description: "Google Gemini Developer API",
    },
    ProviderPreset {
        id: "openrouter",
        aliases: &[],
        display_name: "OpenRouter",
        api: Api::OpenAi,
        base_url: "https://openrouter.ai/api/v1",
        model: "anthropic/claude-sonnet-4",
        context_tokens: Some(200_000),
        max_output_tokens: 16_384,
        description: "OpenRouter unified multi-provider gateway",
    },
    ProviderPreset {
        id: "deepseek",
        aliases: &[],
        display_name: "DeepSeek",
        api: Api::OpenAi,
        base_url: "https://api.deepseek.com/v1",
        model: "deepseek-chat",
        context_tokens: Some(128_000),
        max_output_tokens: 8_192,
        description: "DeepSeek API (deepseek-chat, deepseek-reasoner)",
    },
    ProviderPreset {
        id: "xai",
        aliases: &["grok"],
        display_name: "xAI Grok",
        api: Api::OpenAi,
        base_url: "https://api.x.ai/v1",
        model: "grok-3",
        context_tokens: Some(131_072),
        max_output_tokens: 16_384,
        description: "xAI Grok OpenAI-compatible API",
    },
    ProviderPreset {
        id: "ollama",
        aliases: &[],
        display_name: "Ollama (Local)",
        api: Api::OpenAi,
        base_url: "http://localhost:11434/v1",
        model: "qwen3:8b",
        context_tokens: Some(65_536),
        max_output_tokens: 16_384,
        description: "Local Ollama OpenAI-compatible server",
    },
    ProviderPreset {
        id: "vllm",
        aliases: &[],
        display_name: "vLLM (Local)",
        api: Api::OpenAi,
        base_url: "http://127.0.0.1:8000/v1",
        model: "default",
        context_tokens: Some(65_536),
        max_output_tokens: 16_384,
        description: "Local or LAN vLLM inference server",
    },
    ProviderPreset {
        id: "llama-cpp",
        aliases: &["llamacpp", "llama.cpp", "llama_cpp"],
        display_name: "llama.cpp (Local)",
        api: Api::OpenAi,
        base_url: "http://127.0.0.1:8080/v1",
        model: "default",
        context_tokens: None,
        max_output_tokens: 16_384,
        description: "Local llama.cpp server (llama-server)",
    },
    ProviderPreset {
        id: "lmstudio",
        aliases: &["lm-studio", "lm_studio"],
        display_name: "LM Studio (Local)",
        api: Api::OpenAi,
        base_url: "http://127.0.0.1:1234/v1",
        model: "local-model",
        context_tokens: Some(65_536),
        max_output_tokens: 16_384,
        description: "Local LM Studio OpenAI-compatible API",
    },
];

/// Every built-in preset.
pub fn all_presets() -> &'static [ProviderPreset] {
    PRESETS
}

/// Names presets used to have, with their ids now. [`find_preset`] still takes
/// them, so a script or a habit keeps working; no list or help shows them.
const FORMER_NAMES: &[(&str, &str)] = &[("llama-gate", "llama-cpp"), ("llama_gate", "llama-cpp")];

/// The preset named `name`, by id, alias or former name, ignoring case and
/// outer spaces.
pub fn find_preset(name: &str) -> Option<&'static ProviderPreset> {
    let name = name.trim();
    let name = FORMER_NAMES
        .iter()
        .find(|(former, _)| former.eq_ignore_ascii_case(name))
        .map_or(name, |(_, id)| id);
    PRESETS.iter().find(|preset| {
        [preset.id]
            .into_iter()
            .chain(preset.aliases.iter().copied())
            .any(|candidate| candidate.eq_ignore_ascii_case(name))
    })
}

/// An official vendor host and the credential variables a profile on it may
/// use when it names none.
struct Vendor {
    /// The host equals this domain or ends with `.` plus it.
    domain: &'static str,
    /// Wire formats that vendor serves, so a Gemini profile pointed at an
    /// OpenAI host does not borrow `OPENAI_API_KEY`.
    apis: &'static [Api],
    envs: &'static [&'static str],
}

const COMPATIBLE: &[Api] = &[Api::OpenAi, Api::OpenAiResponses];

const VENDORS: &[Vendor] = &[
    Vendor {
        domain: "openai.com",
        apis: COMPATIBLE,
        envs: &["OPENAI_API_KEY"],
    },
    Vendor {
        domain: "openrouter.ai",
        apis: COMPATIBLE,
        envs: &["OPENROUTER_API_KEY"],
    },
    Vendor {
        domain: "deepseek.com",
        apis: COMPATIBLE,
        envs: &["DEEPSEEK_API_KEY"],
    },
    Vendor {
        domain: "x.ai",
        apis: COMPATIBLE,
        envs: &["XAI_API_KEY"],
    },
    Vendor {
        domain: "generativelanguage.googleapis.com",
        apis: &[Api::Gemini, Api::OpenAi, Api::OpenAiResponses],
        envs: &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
    },
    Vendor {
        domain: "anthropic.com",
        apis: &[Api::Anthropic, Api::OpenAi, Api::OpenAiResponses],
        envs: &["ANTHROPIC_API_KEY"],
    },
];

/// The environment variables whose value a profile with no `api_key` or
/// `api_key_env` is sent, in priority order. Empty means the profile has no
/// ambient credential.
///
/// A credential only goes to the vendor it belongs to, over TLS: the base URL
/// must be `https` and its host the vendor's domain or a subdomain of it
/// (`evilopenai.com`, `openai.com.evil.io` and `http://api.openai.com` all get
/// nothing). A vendor that shares its domain with services anyone can host on
/// (`<bucket>.storage.googleapis.com`) is listed by its API host alone
/// (`generativelanguage.googleapis.com`). Local servers, tunnels and unknown gateways never
/// receive an ambient key.
pub fn default_api_key_envs_for_profile(profile: &Profile) -> &'static [&'static str] {
    let Ok(url) = Url::parse(&profile.base_url) else {
        return &[];
    };
    let Some(host) = url.host_str().filter(|_| url.scheme() == "https") else {
        return &[];
    };
    let host = host.to_ascii_lowercase();
    VENDORS
        .iter()
        .find(|vendor| {
            vendor.apis.contains(&profile.api)
                && (host == vendor.domain
                    || host
                        .strip_suffix(vendor.domain)
                        .is_some_and(|prefix| prefix.ends_with('.')))
        })
        .map_or(&[], |vendor| vendor.envs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on(api: Api, base_url: &str) -> &'static [&'static str] {
        default_api_key_envs_for_profile(&Profile {
            api,
            base_url: base_url.into(),
            ..Profile::default()
        })
    }

    #[test]
    fn every_preset_validates_and_is_found_by_id_and_alias() {
        assert_eq!(all_presets().len(), 11);
        for preset in all_presets() {
            preset
                .to_profile()
                .validate()
                .unwrap_or_else(|e| panic!("preset {} invalid: {e}", preset.id));
            for name in [
                preset.id,
                &preset.id.to_uppercase(),
                &format!(" {} ", preset.id),
            ] {
                assert_eq!(find_preset(name).map(|p| p.id), Some(preset.id), "{name}");
            }
            for alias in preset.aliases {
                assert_eq!(find_preset(alias).map(|p| p.id), Some(preset.id), "{alias}");
            }
        }
        assert_eq!(find_preset("Claude").unwrap().api, Api::Anthropic);
        assert!(find_preset("nonsense").is_none());
        for (former, id) in FORMER_NAMES {
            assert_eq!(find_preset(former).map(|p| p.id), Some(*id), "{former}");
            assert!(all_presets().iter().all(|p| !p.aliases.contains(former)));
        }
    }

    #[test]
    fn preset_ids_and_aliases_are_unique() {
        let mut names: Vec<_> = all_presets()
            .iter()
            .flat_map(|p| [p.id].into_iter().chain(p.aliases.iter().copied()))
            .collect();
        let total = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), total);
    }

    #[test]
    fn local_presets_are_the_ones_on_this_machine() {
        let local: Vec<_> = all_presets()
            .iter()
            .filter(|p| p.is_local())
            .map(|p| p.id)
            .collect();
        assert_eq!(local, ["ollama", "vllm", "llama-cpp", "lmstudio"]);
    }

    #[test]
    fn each_preset_gets_its_own_vendor_variables() {
        for (id, envs) in [
            ("openai", &["OPENAI_API_KEY"][..]),
            ("openai-responses", &["OPENAI_API_KEY"]),
            ("anthropic", &["ANTHROPIC_API_KEY"]),
            ("gemini", &["GEMINI_API_KEY", "GOOGLE_API_KEY"]),
            ("openrouter", &["OPENROUTER_API_KEY"]),
            ("deepseek", &["DEEPSEEK_API_KEY"]),
            ("xai", &["XAI_API_KEY"]),
            ("ollama", &[]),
            ("vllm", &[]),
            ("llama-cpp", &[]),
            ("lmstudio", &[]),
        ] {
            let preset = find_preset(id).unwrap();
            assert_eq!(preset.credential_envs(), envs, "{id}");
            // Left to the vendor table: pinning one variable would hide the rest.
            assert!(preset.to_profile().api_key_env.is_none(), "{id}");
        }
    }

    #[test]
    fn subdomains_of_a_vendor_match_but_lookalikes_do_not() {
        assert_eq!(
            on(
                Api::Gemini,
                "https://generativelanguage.googleapis.com/v1beta"
            ),
            ["GEMINI_API_KEY", "GOOGLE_API_KEY"]
        );
        // The rest of googleapis.com is not the Gemini API, and some of it is
        // hosted by whoever owns the bucket or project.
        for url in [
            "https://googleapis.com/v1",
            "https://storage.googleapis.com/v1",
            "https://my-bucket.storage.googleapis.com/v1",
            "https://us-central1-aiplatform.googleapis.com/v1",
        ] {
            for api in Api::ALL {
                assert!(on(api, url).is_empty(), "{api} {url}");
            }
        }
        assert_eq!(on(Api::OpenAi, "https://openai.com/v1"), ["OPENAI_API_KEY"]);
        for url in [
            "https://evilopenai.com/v1",
            "https://openai.com.evil.io/v1",
            "https://api.openai.com.evil.io/v1",
            "https://api.openai.com./v1",
            "https://not-openai.com/v1",
            "https://my-proxy.ngrok.io/v1",
            "https://my-box.ts.net/v1",
            "https://custom.llm.example.org/v1",
            "https://localhost/v1",
            "https://10.0.0.5/v1",
            "not a url",
        ] {
            for api in Api::ALL {
                assert!(on(api, url).is_empty(), "{api} {url}");
            }
        }
    }

    #[test]
    fn an_ambient_credential_never_goes_over_plain_http() {
        for (api, url) in [
            (Api::OpenAi, "http://api.openai.com/v1"),
            (Api::OpenAiResponses, "http://api.openai.com/v1"),
            (Api::Anthropic, "http://api.anthropic.com/v1"),
            (
                Api::Gemini,
                "http://generativelanguage.googleapis.com/v1beta",
            ),
        ] {
            assert!(on(api, url).is_empty(), "{url}");
        }
    }

    #[test]
    fn a_vendor_key_is_only_offered_to_the_wire_formats_that_vendor_serves() {
        assert!(on(Api::Gemini, "https://api.openai.com/v1").is_empty());
        assert!(on(Api::Anthropic, "https://api.openai.com/v1").is_empty());
        assert!(
            on(
                Api::OpenAi,
                "https://generativelanguage.googleapis.com/v1beta/openai"
            )
            .len()
                == 2
        );
        assert!(on(Api::Gemini, "https://api.anthropic.com/v1").is_empty());
    }
}
