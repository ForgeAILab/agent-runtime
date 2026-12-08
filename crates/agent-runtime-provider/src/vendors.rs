//! Trusted vendor metadata shared by configuration presets and model discovery.

use url::Url;

/// Wire protocol used by a vendor's preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum VendorProtocol {
    OpenAiChatCompletions,
    AnthropicMessages,
    OpenAiResponses,
    GeminiInteractions,
}

/// A known provider preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Vendor {
    /// Stable preset ID. Matches the models.dev vendor ID when one is available.
    pub id: &'static str,
    pub name: &'static str,
    pub protocol: VendorProtocol,
    /// Default API base URL. Braced placeholders require host configuration.
    pub base_url: &'static str,
    /// Account page for obtaining an API key, when applicable.
    pub key_url: Option<&'static str>,
    /// Whether the preset supports discovery at its protocol's listing endpoint.
    pub supports_model_listing: bool,
    /// models.dev vendor ID, if this preset has catalog entries.
    pub catalog_id: Option<&'static str>,
}

use VendorProtocol::{
    AnthropicMessages, GeminiInteractions, OpenAiChatCompletions, OpenAiResponses,
};

const fn vendor(
    id: &'static str,
    name: &'static str,
    protocol: VendorProtocol,
    base_url: &'static str,
    key_url: Option<&'static str>,
    supports_model_listing: bool,
) -> Vendor {
    Vendor {
        id,
        name,
        protocol,
        base_url,
        key_url,
        supports_model_listing,
        catalog_id: Some(id),
    }
}

pub(crate) const ANTHROPIC: Vendor = vendor(
    "anthropic",
    "Anthropic",
    AnthropicMessages,
    "https://api.anthropic.com/v1",
    Some("https://platform.claude.com/settings/keys"),
    true,
);
pub(crate) const AZURE: Vendor = vendor(
    "azure",
    "Azure OpenAI",
    OpenAiChatCompletions,
    "https://{resource_name}.openai.azure.com/openai/v1",
    Some("https://portal.azure.com/"),
    true,
);
pub(crate) const BASETEN: Vendor = vendor(
    "baseten",
    "Baseten",
    OpenAiChatCompletions,
    "https://inference.baseten.co/v1",
    Some("https://app.baseten.co/settings/api_keys"),
    true,
);
pub(crate) const CEREBRAS: Vendor = vendor(
    "cerebras",
    "Cerebras",
    OpenAiChatCompletions,
    "https://api.cerebras.ai/v1",
    Some("https://cloud.cerebras.ai/"),
    true,
);
pub(crate) const CHATGPT: Vendor = Vendor {
    catalog_id: None,
    ..vendor(
        "chatgpt",
        "ChatGPT (Codex)",
        OpenAiResponses,
        "https://chatgpt.com/backend-api/codex",
        None,
        false,
    )
};
pub(crate) const CLOUDFLARE_AI_GATEWAY: Vendor = vendor(
    "cloudflare-ai-gateway",
    "Cloudflare AI Gateway",
    OpenAiChatCompletions,
    "https://gateway.ai.cloudflare.com/v1/{account_id}/{gateway_id}/compat",
    Some("https://dash.cloudflare.com/profile/api-tokens"),
    false,
);
pub(crate) const CLOUDFLARE_WORKERS_AI: Vendor = vendor(
    "cloudflare-workers-ai",
    "Cloudflare Workers AI",
    OpenAiChatCompletions,
    "https://api.cloudflare.com/client/v4/accounts/{account_id}/ai/v1",
    Some("https://dash.cloudflare.com/profile/api-tokens"),
    false,
);
pub(crate) const DEEPINFRA: Vendor = vendor(
    "deepinfra",
    "DeepInfra",
    OpenAiChatCompletions,
    "https://api.deepinfra.com/v1/openai",
    Some("https://deepinfra.com/dash/api_keys"),
    true,
);
pub(crate) const DEEPSEEK: Vendor = vendor(
    "deepseek",
    "DeepSeek",
    OpenAiChatCompletions,
    "https://api.deepseek.com/v1",
    Some("https://platform.deepseek.com/api_keys"),
    true,
);
pub(crate) const FIREWORKS: Vendor = vendor(
    "fireworks-ai",
    "Fireworks AI",
    OpenAiChatCompletions,
    "https://api.fireworks.ai/inference/v1",
    Some("https://app.fireworks.ai/"),
    true,
);
pub(crate) const GOOGLE: Vendor = vendor(
    "google",
    "Google AI Studio",
    GeminiInteractions,
    "https://generativelanguage.googleapis.com/v1beta",
    Some("https://aistudio.google.com/apikey"),
    true,
);
pub(crate) const GROQ: Vendor = vendor(
    "groq",
    "Groq",
    OpenAiChatCompletions,
    "https://api.groq.com/openai/v1",
    Some("https://console.groq.com/keys"),
    true,
);
pub(crate) const KILO: Vendor = vendor(
    "kilo",
    "Kilo AI",
    OpenAiChatCompletions,
    "https://api.kilo.ai/api/gateway",
    Some("https://app.kilo.ai/"),
    true,
);
pub(crate) const LLM_GATEWAY: Vendor = vendor(
    "llmgateway",
    "LLM Gateway",
    OpenAiChatCompletions,
    "https://api.llmgateway.io/v1",
    Some("https://llmgateway.io/dashboard"),
    true,
);
pub(crate) const LOCAL: Vendor = Vendor {
    catalog_id: None,
    ..vendor(
        "local",
        "Local OpenAI-compatible",
        OpenAiChatCompletions,
        "http://localhost:11434/v1",
        None,
        true,
    )
};
pub(crate) const MISTRAL: Vendor = vendor(
    "mistral",
    "Mistral AI",
    OpenAiChatCompletions,
    "https://api.mistral.ai/v1",
    Some("https://console.mistral.ai/api-keys"),
    true,
);
pub(crate) const NVIDIA: Vendor = vendor(
    "nvidia",
    "Nvidia NIM",
    OpenAiChatCompletions,
    "https://integrate.api.nvidia.com/v1",
    Some("https://build.nvidia.com/"),
    true,
);
pub(crate) const OPENAI: Vendor = vendor(
    "openai",
    "OpenAI",
    OpenAiChatCompletions,
    "https://api.openai.com/v1",
    Some("https://platform.openai.com/api-keys"),
    true,
);
pub(crate) const OPENROUTER: Vendor = vendor(
    "openrouter",
    "OpenRouter",
    OpenAiChatCompletions,
    "https://openrouter.ai/api/v1",
    Some("https://openrouter.ai/keys"),
    true,
);
pub(crate) const PERPLEXITY: Vendor = vendor(
    "perplexity",
    "Perplexity",
    OpenAiChatCompletions,
    "https://api.perplexity.ai",
    Some("https://www.perplexity.ai/settings/api"),
    false,
);
pub(crate) const TOGETHER: Vendor = vendor(
    "togetherai",
    "Together AI",
    OpenAiChatCompletions,
    "https://api.together.xyz/v1",
    Some("https://api.together.ai/settings/api-keys"),
    true,
);
pub(crate) const XAI: Vendor = vendor(
    "xai",
    "xAI",
    OpenAiResponses,
    "https://api.x.ai/v1",
    Some("https://console.x.ai/"),
    true,
);
pub(crate) const ZAI: Vendor = vendor(
    "zai",
    "Z.AI",
    OpenAiChatCompletions,
    "https://api.z.ai/api/paas/v4",
    Some("https://z.ai/manage-apikey/apikey-list"),
    false,
);
pub(crate) const ZENMUX: Vendor = vendor(
    "zenmux",
    "ZenMux",
    OpenAiChatCompletions,
    "https://zenmux.ai/api/v1",
    Some("https://zenmux.ai/"),
    true,
);

static VENDORS: &[Vendor] = &[
    ANTHROPIC,
    AZURE,
    BASETEN,
    CEREBRAS,
    CHATGPT,
    CLOUDFLARE_AI_GATEWAY,
    CLOUDFLARE_WORKERS_AI,
    DEEPINFRA,
    DEEPSEEK,
    FIREWORKS,
    GOOGLE,
    GROQ,
    KILO,
    LLM_GATEWAY,
    LOCAL,
    MISTRAL,
    NVIDIA,
    OPENAI,
    OPENROUTER,
    PERPLEXITY,
    TOGETHER,
    XAI,
    ZAI,
    ZENMUX,
];

/// All known vendor presets.
pub fn list_vendors() -> &'static [Vendor] {
    VENDORS
}

/// Looks up a preset by its stable ID.
pub fn find_vendor(id: &str) -> Option<&'static Vendor> {
    VENDORS.iter().find(|vendor| vendor.id == id)
}

/// Looks up a preset by scheme, host, and effective port. Paths are ignored.
/// Azure OpenAI matches a single resource label under its preset domain.
pub fn find_vendor_by_origin(base_url: &str) -> Option<&'static Vendor> {
    let url = Url::parse(base_url).ok()?;
    if !matches!(url.scheme(), "https" | "http")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let host = url.host_str()?.trim_end_matches('.');
    VENDORS.iter().find(|vendor| {
        let Some(authority) = vendor.base_url.split('/').nth(2) else {
            return false;
        };
        if let Some(domain) = authority.strip_prefix("{resource_name}") {
            return url.scheme() == "https"
                && url.port().is_none()
                && host
                    .strip_suffix(domain)
                    .is_some_and(|resource| !resource.is_empty() && !resource.contains('.'));
        }

        let preset = Url::parse(vendor.base_url).expect("valid vendor URL");
        url.scheme() == preset.scheme()
            && Some(host) == preset.host_str()
            && url.port_or_known_default() == preset.port_or_known_default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        anthropic::AnthropicConfig, gemini::GeminiInteractionsConfig, openai::OpenAiConfig,
        responses::ResponsesConfig,
    };
    use agent_runtime_core::provider::AuthKind;

    #[test]
    fn presets_match_vendor_urls_and_origins() {
        let model = "model";
        let presets = [
            ("anthropic", AnthropicConfig::anthropic(model).base_url),
            ("azure", OpenAiConfig::azure(" west ", model).base_url),
            ("baseten", OpenAiConfig::baseten(model).base_url),
            ("cerebras", OpenAiConfig::cerebras(model).base_url),
            ("chatgpt", ResponsesConfig::chatgpt(model).base_url),
            (
                "cloudflare-ai-gateway",
                OpenAiConfig::cloudflare_ai_gateway("account", "gateway", model).base_url,
            ),
            (
                "cloudflare-workers-ai",
                OpenAiConfig::cloudflare_workers_ai("account", model).base_url,
            ),
            ("deepinfra", OpenAiConfig::deepinfra(model).base_url),
            ("deepseek", OpenAiConfig::deepseek(model).base_url),
            ("fireworks-ai", OpenAiConfig::fireworks(model).base_url),
            ("google", GeminiInteractionsConfig::google(model).base_url),
            ("groq", OpenAiConfig::groq(model).base_url),
            ("kilo", OpenAiConfig::kilo(model).base_url),
            ("llmgateway", OpenAiConfig::llmgateway(model).base_url),
            ("local", OpenAiConfig::local(model).base_url),
            ("mistral", OpenAiConfig::mistral(model).base_url),
            ("nvidia", OpenAiConfig::nvidia(model).base_url),
            ("openai", OpenAiConfig::openai(model).base_url),
            ("openrouter", OpenAiConfig::openrouter(model).base_url),
            ("perplexity", OpenAiConfig::perplexity(model).base_url),
            ("togetherai", OpenAiConfig::togetherai(model).base_url),
            ("xai", ResponsesConfig::xai(model).base_url),
            ("zai", OpenAiConfig::zai(model).base_url),
            ("zenmux", OpenAiConfig::zenmux(model).base_url),
        ];
        assert_eq!(list_vendors().len(), presets.len());
        for (id, url) in presets {
            let vendor = find_vendor(id).unwrap();
            assert_eq!(find_vendor_by_origin(&url), Some(vendor));
            assert_eq!(
                url,
                vendor
                    .base_url
                    .replace("{account_id}", "account")
                    .replace("{gateway_id}", "gateway")
                    .replace("{resource_name}", "west")
            );
        }
        assert_eq!(ResponsesConfig::openai(model).base_url, OPENAI.base_url);
        assert_eq!(LOCAL.catalog_id, None);
        assert_eq!(LOCAL.key_url, None);
        let local = OpenAiConfig::local(model);
        assert_eq!(local.capabilities.auth, AuthKind::None);
        assert!(local.api_key.is_none());
    }

    #[test]
    fn origins_ignore_paths_and_honor_scheme_host_and_port() {
        assert_eq!(
            find_vendor_by_origin("https://API.OPENAI.COM.:443/other"),
            Some(&OPENAI)
        );
        for url in [
            "http://api.openai.com/v1",
            "https://api.openai.com:444/v1",
            "https://api.openai.com.example.net/v1",
            "https://api.openai.com@example.net/v1",
            "https://two.labels.openai.azure.com/openai/v1",
            "https://openai.azure.com/openai/v1",
            "http://localhost:1234/v1",
            "file:///tmp/models",
        ] {
            assert!(find_vendor_by_origin(url).is_none(), "{url}");
        }
    }
}
