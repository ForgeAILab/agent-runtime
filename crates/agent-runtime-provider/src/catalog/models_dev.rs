//! An offline-first models.dev catalog source.
//!
//! models.dev publishes limits, modalities, and capability flags for a large
//! set of models. That is genuinely useful metadata and it is also *someone
//! else's document*, so this module treats it accordingly:
//!
//! - [`ModelsDevSource::lookup`] reads the host cache and nothing else. It is
//!   synchronous and cannot reach the network, so a turn can never block on
//!   models.dev being reachable.
//! - [`ModelsDevRefresher::refresh`] is the only thing that fetches. It runs on
//!   the control plane, uses a conditional GET, validates the payload into the
//!   neutral schema, and writes the cache for *later* snapshots.
//! - Parsed records never populate `tokenizer`, `request_adapter`, or
//!   `cache_policy`. Those are provider- and tokenizer-owned facts; a remote
//!   catalog that priced cache reads still does not get to say where a cache
//!   marker goes or how long it lives.
//!
//! Everything from the document is untrusted until validated: unknown fields
//! are ignored, malformed entries are skipped rather than poisoning the batch,
//! and absurd limits are rejected.

use std::fmt;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value};

use agent_runtime_core::catalog::{
    CatalogSource, Modality, ModelCatalogSource, ModelLimits, ModelRecord,
};
use agent_runtime_core::clock::Clock;
use agent_runtime_core::provider::{
    AuthKind, Capabilities, ModelId, PromptCacheControl, ProviderError, ProviderErrorKind,
    ReasoningSupport,
};

use super::{CachedCatalog, CatalogCache, CatalogResponse, CatalogTransport, StalePolicy};
use crate::transport::HttpRequest;

/// The canonical models.dev catalog endpoint.
pub const MODELS_DEV_URL: &str = "https://models.dev/api.json";

/// The largest context window accepted from remote data. A document claiming
/// more than this is treated as malformed rather than trusted: an inflated
/// limit is exactly the failure that would let a request past preflight
/// enforcement.
pub const MAX_ACCEPTED_CONTEXT_TOKENS: u32 = 100_000_000;

/// Validated metadata for one model in the cached catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogModel {
    pub id: ModelId,
    pub name: Option<String>,
    /// Release date in YYYY-MM or YYYY-MM-DD form.
    pub release_date: Option<String>,
    pub limits: ModelLimits,
    pub tools: Option<bool>,
    pub reasoning: Option<ReasoningSupport>,
    pub input_modalities: Option<Vec<Modality>>,
    pub output_modalities: Option<Vec<Modality>>,
}

/// A models.dev catalog source backed by a host-owned cache.
#[derive(Debug, Clone)]
pub struct ModelsDevSource {
    cache: Arc<dyn CatalogCache>,
    clock: Arc<dyn Clock>,
    stale_policy: StalePolicy,
}

impl ModelsDevSource {
    /// A source reading `cache`, using `clock` to evaluate staleness.
    pub fn new(cache: Arc<dyn CatalogCache>, clock: Arc<dyn Clock>) -> Self {
        Self {
            cache,
            clock,
            stale_policy: StalePolicy::UseStale,
        }
    }

    /// Sets how stale cached data is treated.
    pub fn with_stale_policy(mut self, policy: StalePolicy) -> Self {
        self.stale_policy = policy;
        self
    }

    /// Lists one vendor's valid cached models, newest release first.
    /// Returns an empty list for missing or unacceptable cache data.
    pub fn list_models(&self, vendor_id: &str) -> Vec<CatalogModel> {
        let Some((_, document)) = self.load_document() else {
            return Vec::new();
        };
        let Some(models) = vendor_models(&document, vendor_id) else {
            return Vec::new();
        };
        let mut models: Vec<_> = models
            .iter()
            .filter_map(|(id, entry)| catalog_model(id, entry))
            .collect();
        models.sort_by(|a, b| {
            b.release_date
                .cmp(&a.release_date)
                .then_with(|| {
                    a.name
                        .as_deref()
                        .unwrap_or(a.id.as_str())
                        .cmp(b.name.as_deref().unwrap_or(b.id.as_str()))
                })
                .then_with(|| a.id.as_str().cmp(b.id.as_str()))
        });
        models
    }

    /// Searches all cached providers for a model matching `model_id`, checking
    /// first-party makers before aggregators and applying exact, case-folded,
    /// final-segment, and separator-folded matching in priority order.
    pub fn find_model_by_id(&self, model_id: &str) -> Option<CatalogModel> {
        let query = model_id.trim();
        if query.is_empty() {
            return None;
        }
        let (_, document) = self.load_document()?;
        let providers = document.as_object()?;
        let ordered = prioritized_providers(providers);
        let query_segment = final_segment(query);
        let query_folded = folded_model_alias(query);
        let matches_tier = |tier: usize, id: &str| match tier {
            0 => id == query,
            1 => id.eq_ignore_ascii_case(query),
            2 => final_segment(id).eq_ignore_ascii_case(query_segment),
            _ => folded_model_alias(id) == query_folded,
        };
        let mut partial_fallback: Option<CatalogModel> = None;
        for tier in 0..4 {
            for models in &ordered {
                for (id, entry) in *models {
                    if !matches_tier(tier, id) {
                        continue;
                    }
                    let Some(parsed) = catalog_model(id, entry) else {
                        continue;
                    };
                    if parsed.limits.max_output_tokens > 0
                        && parsed.limits.max_output_tokens < parsed.limits.context_tokens
                    {
                        return Some(parsed);
                    }
                    if partial_fallback.is_none() {
                        partial_fallback = Some(parsed);
                    }
                }
            }
            if partial_fallback.is_some() {
                return partial_fallback;
            }
        }
        None
    }

    fn load_document(&self) -> Option<(CachedCatalog, Value)> {
        let cached = self.cache.load()?;
        if !self.stale_policy.accepts(&cached, self.clock.now()) {
            return None;
        }
        let document = serde_json::from_str(&cached.body).ok()?;
        Some((cached, document))
    }
}

impl ModelCatalogSource for ModelsDevSource {
    fn source(&self) -> CatalogSource {
        CatalogSource::CachedRemote
    }

    fn name(&self) -> &str {
        "models.dev"
    }

    fn lookup(&self, provider: &str, model: &ModelId) -> Option<ModelRecord> {
        let (cached, document) = self.load_document()?;
        let (raw, limits) = parse_model(
            model.as_str(),
            vendor_models(&document, provider)?.get(model.as_str())?,
        )?;
        let mut record = raw.to_record(limits);
        record.retrieved = Some(cached.retrieved);
        if let Some(revision) = cached.revision {
            record.revision = Some(revision);
        }
        Some(record)
    }
}

/// Refreshes the models.dev cache. Control-plane only.
#[derive(Clone)]
pub struct ModelsDevRefresher {
    transport: Arc<dyn CatalogTransport>,
    cache: Arc<dyn CatalogCache>,
    clock: Arc<dyn Clock>,
    url: String,
}

impl fmt::Debug for ModelsDevRefresher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelsDevRefresher")
            .field("transport", &self.transport)
            .field("cache", &self.cache)
            .field("clock", &self.clock)
            .field("url", &crate::error_redaction::url_for_debug(&self.url))
            .finish()
    }
}

/// What one refresh did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshOutcome {
    /// A new document was validated and stored.
    Updated,
    /// The origin reported the cached revision is still current.
    Unchanged,
}

impl ModelsDevRefresher {
    /// A refresher fetching [`MODELS_DEV_URL`] through `transport` into `cache`.
    pub fn new(
        transport: Arc<dyn CatalogTransport>,
        cache: Arc<dyn CatalogCache>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            transport,
            cache,
            clock,
            url: MODELS_DEV_URL.to_owned(),
        }
    }

    /// Overrides the catalog URL (for a mirror or a fixture).
    pub fn with_url(mut self, url: impl Into<String>) -> Self {
        self.url = url.into();
        self
    }

    /// Fetches conditionally, validates, and stores. Never called from the
    /// request path.
    pub async fn refresh(&self) -> Result<RefreshOutcome, ProviderError> {
        let cached = self.cache.load();
        let if_none_match = cached.as_ref().and_then(|c| c.revision.clone());

        let request = HttpRequest {
            url: self.url.clone(),
            headers: Vec::new(),
            body: Vec::new(),
        };
        let response = self
            .transport
            .get(request, if_none_match.as_deref())
            .await?;

        let (body, revision) = match response {
            CatalogResponse::NotModified => return Ok(RefreshOutcome::Unchanged),
            CatalogResponse::Fresh { body, revision } => (body, revision),
        };

        let body = String::from_utf8(body).map_err(|_| {
            ProviderError::new(
                ProviderErrorKind::BadRequest,
                "models.dev catalog was not valid UTF-8",
            )
        })?;
        validate_document(&body)?;

        let mut catalog = CachedCatalog::new(body, self.clock.now());
        if let Some(revision) = revision {
            catalog = catalog.with_revision(revision);
        }
        self.cache.store(catalog).await?;
        Ok(RefreshOutcome::Updated)
    }
}

/// Validates that a document is parseable and shaped like a catalog, before it
/// is allowed into the cache. Individual malformed models are tolerated and
/// skipped at lookup; a document that is not a catalog at all is rejected here.
fn validate_document(body: &str) -> Result<(), ProviderError> {
    let document: Value = serde_json::from_str(body).map_err(|e| {
        ProviderError::new(
            ProviderErrorKind::BadRequest,
            format!("models.dev catalog is not valid JSON: {e}"),
        )
    })?;
    if !document.is_object() {
        return Err(ProviderError::new(
            ProviderErrorKind::BadRequest,
            "models.dev catalog is not a provider-keyed object",
        ));
    }
    Ok(())
}

/// The bounded subset of a models.dev model entry this crate understands.
/// Unknown fields are ignored by construction.
#[derive(Debug, Deserialize)]
struct RawModel {
    #[serde(default)]
    limit: Option<RawLimit>,
    #[serde(default)]
    modalities: Option<RawModalities>,
    #[serde(default)]
    reasoning: Option<bool>,
    #[serde(default)]
    tool_call: Option<bool>,
    #[serde(default)]
    attachment: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct RawLimit {
    #[serde(default)]
    context: Option<u64>,
    #[serde(default)]
    input: Option<u64>,
    #[serde(default)]
    output: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct RawModalities {
    #[serde(default)]
    input: Option<Vec<String>>,
    #[serde(default)]
    output: Option<Vec<String>>,
}

fn catalog_model(id: &str, entry: &Value) -> Option<CatalogModel> {
    let (raw, limits) = parse_model(id, entry)?;
    Some(CatalogModel {
        id: ModelId::new(id),
        name: entry
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
            .map(str::to_owned),
        release_date: entry
            .get("release_date")
            .and_then(Value::as_str)
            .filter(|date| valid_release_date(date))
            .map(str::to_owned),
        limits,
        tools: raw.tool_call,
        reasoning: raw.reasoning.map(reasoning_support),
        input_modalities: raw.input_modalities(),
        output_modalities: raw.output_modalities(),
    })
}

const CANONICAL_MODEL_MAKERS: &[&str] = &[
    "anthropic",
    "openai",
    "google",
    "deepseek",
    "xai",
    "zai",
    "mistral",
    "zhipuai",
    "alibaba",
    "moonshotai",
    "minimax",
    "cohere",
];

fn prioritized_providers(providers: &Map<String, Value>) -> Vec<&Map<String, Value>> {
    let mut seen = std::collections::HashSet::new();
    let mut ordered = Vec::new();
    let mut push = |provider_id: &str| {
        if !seen.insert(provider_id.to_owned()) {
            return;
        }
        if let Some(models) = providers
            .get(provider_id)
            .and_then(|provider| provider.get("models"))
            .and_then(Value::as_object)
        {
            ordered.push(models);
        }
    };
    for provider_id in CANONICAL_MODEL_MAKERS {
        push(provider_id);
    }
    for vendor in crate::vendors::list_vendors() {
        if let Some(catalog_id) = vendor.catalog_id {
            push(catalog_id);
        }
    }
    for (provider_id, provider) in providers {
        if seen.contains(provider_id) {
            continue;
        }
        if let Some(models) = provider.get("models").and_then(Value::as_object) {
            ordered.push(models);
        }
    }
    ordered
}

fn final_segment(value: &str) -> &str {
    value.rsplit('/').next().unwrap_or(value)
}

fn folded_model_alias(value: &str) -> String {
    final_segment(value)
        .chars()
        .map(|character| match character {
            '.' | '_' | '-' => '-',
            character => character.to_ascii_lowercase(),
        })
        .collect()
}

fn vendor_models<'a>(document: &'a Value, provider: &str) -> Option<&'a Map<String, Value>> {
    document.get(provider)?.get("models")?.as_object()
}

fn parse_model(id: &str, entry: &Value) -> Option<(RawModel, ModelLimits)> {
    if id.trim().is_empty() {
        return None;
    }
    let raw = RawModel::deserialize(entry).ok()?;
    let limit = raw.limit.as_ref()?;
    let context = u32::try_from(limit.context?).ok()?;
    let input = u32::try_from(limit.input.unwrap_or(u64::from(context))).ok()?;
    let output = u32::try_from(limit.output.unwrap_or(0)).ok()?;
    if context > MAX_ACCEPTED_CONTEXT_TOKENS || input == 0 || input > context || output > context {
        return None;
    }
    Some((raw, ModelLimits::new(context, input, output)))
}

impl RawModel {
    fn input_modalities(&self) -> Option<Vec<Modality>> {
        self.modalities
            .as_ref()
            .and_then(|modalities| modalities.input.as_deref())
            .map(parse_modalities)
            .or_else(|| {
                (self.attachment == Some(true)).then(|| vec![Modality::Text, Modality::Document])
            })
    }

    fn output_modalities(&self) -> Option<Vec<Modality>> {
        self.modalities
            .as_ref()
            .and_then(|modalities| modalities.output.as_deref())
            .map(parse_modalities)
    }

    fn to_record(&self, limits: ModelLimits) -> ModelRecord {
        let mut record = ModelRecord::new().with_limits(limits);
        record.input_modalities = self.input_modalities();
        record.output_modalities = self.output_modalities();
        record.capabilities = Some(Capabilities {
            hosted_web_search: false,
            streaming: true,
            tools: self.tool_call.unwrap_or(false),
            reasoning: reasoning_support(self.reasoning.unwrap_or(false)),
            structured_output: false,
            usage: true,
            cache: false,
            prompt_cache: PromptCacheControl::None,
            cache_contract: None,
            auth: AuthKind::ApiKey,
            continuation: false,
            max_output_tokens: (limits.max_output_tokens > 0).then_some(limits.max_output_tokens),
        });
        record
    }
}

fn reasoning_support(supported: bool) -> ReasoningSupport {
    if supported {
        ReasoningSupport::Fixed
    } else {
        ReasoningSupport::Unsupported
    }
}

fn valid_release_date(date: &str) -> bool {
    let mut parts = date.split('-');
    let Some(year) = parts.next().filter(|part| part.len() == 4) else {
        return false;
    };
    let Some(month) = parts.next().filter(|part| part.len() == 2) else {
        return false;
    };
    if !date
        .bytes()
        .all(|byte| byte.is_ascii_digit() || byte == b'-')
    {
        return false;
    }
    let Ok(year) = year.parse::<u16>() else {
        return false;
    };
    let days = match month {
        "02" if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        "02" => 28,
        "04" | "06" | "09" | "11" => 30,
        "01" | "03" | "05" | "07" | "08" | "10" | "12" => 31,
        _ => return false,
    };
    parts.next().is_none_or(|day| {
        day.len() == 2 && day.parse::<u8>().is_ok_and(|day| (1..=days).contains(&day))
    }) && parts.next().is_none()
}

/// Maps models.dev modality slugs onto the neutral vocabulary, dropping any
/// slug this runtime does not model.
fn parse_modalities(raw: &[String]) -> Vec<Modality> {
    let mut out: Vec<Modality> = raw
        .iter()
        .filter_map(|slug| match slug.to_lowercase().as_str() {
            "text" => Some(Modality::Text),
            "image" => Some(Modality::Image),
            "audio" => Some(Modality::Audio),
            "video" => Some(Modality::Video),
            "pdf" | "document" => Some(Modality::Document),
            _ => None,
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// An in-memory [`CatalogCache`], for tests and for hosts with no durable
/// storage.
#[derive(Debug, Default)]
pub struct MemoryCatalogCache {
    inner: std::sync::Mutex<Option<CachedCatalog>>,
}

impl MemoryCatalogCache {
    /// An empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// A cache pre-populated with `catalog`.
    pub fn with_catalog(catalog: CachedCatalog) -> Self {
        Self {
            inner: std::sync::Mutex::new(Some(catalog)),
        }
    }
}

#[async_trait::async_trait]
impl CatalogCache for MemoryCatalogCache {
    fn load(&self) -> Option<CachedCatalog> {
        self.inner.lock().expect("catalog cache poisoned").clone()
    }

    async fn store(&self, catalog: CachedCatalog) -> Result<(), ProviderError> {
        *self.inner.lock().expect("catalog cache poisoned") = Some(catalog);
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use agent_runtime_core::catalog::{
        LayeredModelCatalog, ModelCatalog, ModelProfileErrorKind, ProfileField, StaticSource,
    };
    use agent_runtime_core::clock::Timestamp;
    use std::sync::Mutex;

    const DOCUMENT: &str = r#"{
        "openai": {
            "id": "openai",
            "models": {
                "gpt-x": {
                    "id": "gpt-x",
                    "limit": { "context": 128000, "output": 16000 },
                    "modalities": { "input": ["text", "image"], "output": ["text"] },
                    "reasoning": true,
                    "tool_call": true,
                    "cost": { "input": 1.0, "cache_read": 0.1 }
                }
            }
        }
    }"#;

    const LIST_DOCUMENT: &str = r#"{
        "google": {
            "api": "https://untrusted.example/v1",
            "models": {
                "chat-alpha": {
                    "name": "Alpha", "release_date": "2026-10-02",
                    "limit": {"context": 8000, "input": 6000, "output": 1000},
                    "modalities": {"input": ["text", "image", "image"], "output": ["text"]},
                    "tool_call": true, "reasoning": true
                },
                "chat-zulu": {
                    "name": "Zulu", "release_date": "2026-10-02",
                    "limit": {"context": 7000, "output": 1000},
                    "modalities": {"output": ["text"]},
                    "tool_call": true, "reasoning": false
                },
                "chat-older": {
                    "name": "Older", "release_date": "2026-09",
                    "limit": {"context": 7000, "output": 1000},
                    "modalities": {"output": ["text"]}, "tool_call": true
                },
                "chat-undated": {
                    "release_date": "2026-02-30",
                    "limit": {"context": 5000, "output": 1000},
                    "modalities": {"output": ["text"]}, "tool_call": true
                },
                "without-tools": {
                    "limit": {"context": 5000, "output": 1000},
                    "modalities": {"output": ["text"]}, "tool_call": false
                },
                "embedding": {
                    "limit": {"context": 1000},
                    "modalities": {"output": ["embedding"]}, "tool_call": true
                },
                "unknown-output": {
                    "limit": {"context": 1000}, "tool_call": true
                },
                "unknown-tools": {
                    "limit": {"context": 1000}, "modalities": {"output": ["text"]}
                },
                "absurd": {"limit": {"context": 100000001}},
                "bad-input": {"limit": {"context": 1000, "input": 1001}},
                "zero-input": {"limit": {"context": 1000, "input": 0}},
                "bad-output": {"limit": {"context": 1000, "output": 1001}},
                "malformed": {"limit": {"context": "1000"}},
                "": {"limit": {"context": 1000}}
            }
        },
        "other": {"models": {"other-model": {"limit": {"context": 3000}}}}
    }"#;

    pub(crate) fn discovery_fixture() -> ModelsDevSource {
        cached_source(LIST_DOCUMENT, 0, 10)
    }

    #[test]
    fn listing_and_lookup_share_limit_validation_and_cache_policy() {
        let source = discovery_fixture();
        let listed = source.list_models("google");
        let ids: Vec<_> = listed.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "chat-alpha",
                "chat-zulu",
                "chat-older",
                "chat-undated",
                "embedding",
                "unknown-output",
                "unknown-tools",
                "without-tools"
            ]
        );
        let alpha = &listed[0];
        assert_eq!(alpha.name.as_deref(), Some("Alpha"));
        assert_eq!(alpha.limits, ModelLimits::new(8000, 6000, 1000));
        assert_eq!(alpha.tools, Some(true));
        assert_eq!(alpha.reasoning, Some(ReasoningSupport::Fixed));
        assert_eq!(
            alpha.input_modalities,
            Some(vec![Modality::Text, Modality::Image])
        );
        assert_eq!(alpha.output_modalities, Some(vec![Modality::Text]));
        assert_eq!(
            source.lookup("google", &alpha.id).unwrap().max_input_tokens,
            Some(6000)
        );
        assert_eq!(listed[1].limits.max_input_tokens, 7000);
        assert_eq!(listed[2].release_date.as_deref(), Some("2026-09"));
        assert_eq!(listed[3].release_date, None);
        for id in [
            "absurd",
            "bad-input",
            "zero-input",
            "bad-output",
            "malformed",
            "",
        ] {
            assert!(source.lookup("google", &ModelId::new(id)).is_none());
        }
        assert!(source.list_models("missing").is_empty());
        assert!(
            source
                .with_stale_policy(StalePolicy::RejectStale { max_age_ms: 5 })
                .list_models("google")
                .is_empty()
        );
    }

    #[derive(Debug)]
    struct FixedClock(u64);
    impl Clock for FixedClock {
        fn now(&self) -> Timestamp {
            Timestamp(self.0)
        }
    }

    #[derive(Debug, Default)]
    struct ScriptedTransport {
        response: Mutex<Option<CatalogResponse>>,
        seen_if_none_match: Mutex<Option<Option<String>>>,
    }

    #[async_trait::async_trait]
    impl CatalogTransport for ScriptedTransport {
        async fn get(
            &self,
            _request: HttpRequest,
            if_none_match: Option<&str>,
        ) -> Result<CatalogResponse, ProviderError> {
            *self.seen_if_none_match.lock().unwrap() = Some(if_none_match.map(str::to_owned));
            Ok(self
                .response
                .lock()
                .unwrap()
                .clone()
                .unwrap_or(CatalogResponse::NotModified))
        }
    }

    fn cached_source(body: &str, retrieved: u64, now: u64) -> ModelsDevSource {
        let cache = Arc::new(MemoryCatalogCache::with_catalog(
            CachedCatalog::new(body, Timestamp(retrieved)).with_revision("etag-1"),
        ));
        ModelsDevSource::new(cache, Arc::new(FixedClock(now)))
    }

    #[test]
    fn a_cached_catalog_resolves_a_known_model_with_no_network_call() {
        let source = cached_source(DOCUMENT, 0, 10);
        let record = source
            .lookup("openai", &ModelId::new("gpt-x"))
            .expect("model present in the cached document");

        assert_eq!(record.context_tokens, Some(128_000));
        assert_eq!(record.max_output_tokens, Some(16_000));
        assert_eq!(
            record.input_modalities.as_deref(),
            Some([Modality::Text, Modality::Image].as_slice())
        );
        assert_eq!(record.revision.as_deref(), Some("etag-1"));
        assert_eq!(record.retrieved, Some(Timestamp(0)));
    }

    #[test]
    fn remote_data_never_declares_tokenizer_adapter_or_cache_semantics() {
        let source = cached_source(DOCUMENT, 0, 10);
        let record = source.lookup("openai", &ModelId::new("gpt-x")).unwrap();

        // The fixture prices `cache_read`; that must not become a cache policy.
        assert!(record.tokenizer.is_none());
        assert!(record.request_adapter.is_none());
        assert!(record.cache_policy.is_none());
    }

    #[test]
    fn the_source_contributes_below_provider_local_configuration() {
        let source = cached_source(DOCUMENT, 0, 10);
        assert_eq!(source.source(), CatalogSource::CachedRemote);

        let catalog = LayeredModelCatalog::new()
            .with_source(Arc::new(source))
            .with_source(Arc::new(
                StaticSource::new("provider", CatalogSource::ProviderLocal).with_model(
                    "gpt-x",
                    ModelRecord::new().with_limits(ModelLimits::new(32_000, 32_000, 4_000)),
                ),
            ));

        let profile = catalog.resolve("openai", &ModelId::new("gpt-x")).unwrap();
        assert_eq!(profile.limits.context_tokens, 32_000);
        assert_eq!(
            profile
                .provenance_of(ProfileField::ContextTokens)
                .unwrap()
                .source,
            CatalogSource::ProviderLocal
        );
    }

    #[test]
    fn a_stale_document_is_refused_when_policy_rejects_stale_data() {
        let source = cached_source(DOCUMENT, 0, 10_000)
            .with_stale_policy(StalePolicy::RejectStale { max_age_ms: 1_000 });
        assert!(source.lookup("openai", &ModelId::new("gpt-x")).is_none());

        // And the runtime then fails closed rather than inventing a window.
        let catalog = LayeredModelCatalog::new().with_source(Arc::new(source));
        assert_eq!(
            catalog
                .resolve("openai", &ModelId::new("gpt-x"))
                .unwrap_err()
                .kind,
            ModelProfileErrorKind::UnknownModel
        );
    }

    #[test]
    fn an_unknown_provider_or_model_yields_no_record() {
        let source = cached_source(DOCUMENT, 0, 10);
        assert!(source.lookup("anthropic", &ModelId::new("gpt-x")).is_none());
        assert!(source.lookup("openai", &ModelId::new("gpt-y")).is_none());
    }

    #[test]
    fn an_entry_with_an_absurd_context_window_is_treated_as_malformed() {
        let body = r#"{"openai":{"models":{"m":{"limit":{"context":999999999999,"output":1}}}}}"#;
        let source = cached_source(body, 0, 10);
        assert!(source.lookup("openai", &ModelId::new("m")).is_none());
    }

    #[test]
    fn an_entry_whose_output_exceeds_its_context_is_rejected() {
        let body = r#"{"openai":{"models":{"m":{"limit":{"context":1000,"output":2000}}}}}"#;
        let source = cached_source(body, 0, 10);
        assert!(source.lookup("openai", &ModelId::new("m")).is_none());
    }

    #[test]
    fn a_malformed_cached_document_yields_no_record_instead_of_panicking() {
        let source = cached_source("not json at all", 0, 10);
        assert!(source.lookup("openai", &ModelId::new("gpt-x")).is_none());
    }

    #[test]
    fn an_empty_cache_yields_no_record() {
        let source =
            ModelsDevSource::new(Arc::new(MemoryCatalogCache::new()), Arc::new(FixedClock(0)));
        assert!(source.lookup("openai", &ModelId::new("gpt-x")).is_none());
    }

    #[tokio::test]
    async fn refresh_sends_the_cached_revision_and_stores_a_new_document() {
        let transport = Arc::new(ScriptedTransport::default());
        *transport.response.lock().unwrap() = Some(CatalogResponse::Fresh {
            body: DOCUMENT.as_bytes().to_vec(),
            revision: Some("etag-2".into()),
        });
        let cache = Arc::new(MemoryCatalogCache::with_catalog(
            CachedCatalog::new("{}", Timestamp(0)).with_revision("etag-1"),
        ));
        let refresher =
            ModelsDevRefresher::new(transport.clone(), cache.clone(), Arc::new(FixedClock(500)));

        assert_eq!(refresher.refresh().await.unwrap(), RefreshOutcome::Updated);
        assert_eq!(
            transport.seen_if_none_match.lock().unwrap().clone(),
            Some(Some("etag-1".to_string()))
        );

        let stored = cache.load().unwrap();
        assert_eq!(stored.revision.as_deref(), Some("etag-2"));
        assert_eq!(stored.retrieved, Timestamp(500));
    }

    #[tokio::test]
    async fn a_not_modified_response_leaves_the_cache_untouched() {
        let transport = Arc::new(ScriptedTransport::default());
        *transport.response.lock().unwrap() = Some(CatalogResponse::NotModified);
        let cache = Arc::new(MemoryCatalogCache::with_catalog(
            CachedCatalog::new(DOCUMENT, Timestamp(0)).with_revision("etag-1"),
        ));
        let refresher =
            ModelsDevRefresher::new(transport, cache.clone(), Arc::new(FixedClock(900)));

        assert_eq!(
            refresher.refresh().await.unwrap(),
            RefreshOutcome::Unchanged
        );
        assert_eq!(cache.load().unwrap().retrieved, Timestamp(0));
    }

    #[tokio::test]
    async fn an_invalid_document_is_rejected_before_it_reaches_the_cache() {
        let transport = Arc::new(ScriptedTransport::default());
        *transport.response.lock().unwrap() = Some(CatalogResponse::Fresh {
            body: b"[\"not\", \"a\", \"catalog\"]".to_vec(),
            revision: None,
        });
        let cache = Arc::new(MemoryCatalogCache::new());
        let refresher = ModelsDevRefresher::new(transport, cache.clone(), Arc::new(FixedClock(0)));

        assert!(refresher.refresh().await.is_err());
        assert!(cache.load().is_none());
    }

    #[tokio::test]
    async fn a_refresh_during_a_turn_does_not_change_an_already_resolved_profile() {
        let cache = Arc::new(MemoryCatalogCache::with_catalog(CachedCatalog::new(
            DOCUMENT,
            Timestamp(0),
        )));
        let source = ModelsDevSource::new(cache.clone(), Arc::new(FixedClock(10)));
        let catalog = LayeredModelCatalog::new().with_source(Arc::new(source));

        // The turn freezes its profile here.
        let frozen = catalog.resolve("openai", &ModelId::new("gpt-x")).unwrap();

        let transport = Arc::new(ScriptedTransport::default());
        *transport.response.lock().unwrap() = Some(CatalogResponse::Fresh {
            body: r#"{"openai":{"models":{"gpt-x":{"limit":{"context":8000,"output":1000}}}}}"#
                .as_bytes()
                .to_vec(),
            revision: None,
        });
        ModelsDevRefresher::new(transport, cache, Arc::new(FixedClock(20)))
            .refresh()
            .await
            .unwrap();

        assert_eq!(frozen.limits.context_tokens, 128_000);
        // A later snapshot sees the new revision.
        let later = catalog.resolve("openai", &ModelId::new("gpt-x")).unwrap();
        assert_eq!(later.limits.context_tokens, 8_000);
    }

    #[test]
    fn find_model_by_id_prefers_first_party_makers_and_matches_normalized_aliases() {
        let doc = r#"{
            "azure": {
                "models": {
                    "deepseek-v4-flash": {
                        "name": "Azure DeepSeek V4 Flash",
                        "limit": { "context": 1000000, "output": 384000 },
                        "tool_call": true,
                        "reasoning": true
                    }
                }
            },
            "deepseek": {
                "models": {
                    "deepseek-v4-flash": {
                        "name": "DeepSeek V4 Flash",
                        "limit": { "context": 1048576, "output": 393216 },
                        "tool_call": true,
                        "reasoning": true
                    },
                    "deepseek-v4.1-flash": {
                        "name": "DeepSeek V4.1 Flash",
                        "limit": { "context": 1048576, "output": 393216 },
                        "tool_call": true,
                        "reasoning": true
                    }
                }
            }
        }"#;
        let source = cached_source(doc, 0, 10);

        let exact = source.find_model_by_id("deepseek-v4-flash").unwrap();
        assert_eq!(exact.name.as_deref(), Some("DeepSeek V4 Flash"));
        assert_eq!(
            exact.limits,
            ModelLimits::new(1_048_576, 1_048_576, 393_216)
        );

        let cased = source.find_model_by_id("DeepSeek-V4-Flash").unwrap();
        assert_eq!(cased.limits, exact.limits);

        let prefixed = source
            .find_model_by_id("deepseek/deepseek-v4-flash")
            .unwrap();
        assert_eq!(prefixed.limits, exact.limits);

        let folded = source.find_model_by_id("deepseek-v4-1-flash").unwrap();
        assert_eq!(folded.name.as_deref(), Some("DeepSeek V4.1 Flash"));
        assert_eq!(
            folded.limits,
            ModelLimits::new(1_048_576, 1_048_576, 393_216)
        );

        assert!(source.find_model_by_id("   ").is_none());
        assert!(source.find_model_by_id("nonexistent-model").is_none());
    }
}
