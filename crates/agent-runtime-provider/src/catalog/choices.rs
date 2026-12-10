//! Models available for selection and offline profile resolution.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use agent_runtime_core::catalog::{
    ExplicitSource, LayeredModelCatalog, Modality, ModelCatalog, ModelCatalogSource, ModelLimits,
    ModelProfileError, ModelRecord, ResolvedModelProfile, StaticSource,
};
use agent_runtime_core::provider::{ModelId, ReasoningSupport};

use super::models_dev::{CatalogModel, ModelsDevSource};
use crate::discovery::DiscoveredModel;
use crate::vendors::Vendor;

/// The source of one fact shown in a model choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ChoiceSource {
    /// The cached models.dev entry.
    Catalog,
    /// The provider's model listing.
    Provider,
    /// A display name copied from the model ID.
    ModelId,
}

/// A fact and its source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sourced<T> {
    pub value: T,
    pub source: ChoiceSource,
}

impl<T> Sourced<T> {
    fn new(value: T, source: ChoiceSource) -> Self {
        Self { value, source }
    }
}

/// Limits shown in a choice. Provider listings can report individual caps
/// without establishing a total context window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChoiceLimits {
    pub context_tokens: Option<u32>,
    pub max_input_tokens: Option<u32>,
    pub max_output_tokens: Option<u32>,
}

/// A selectable model with the known metadata and its provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelChoice {
    pub id: ModelId,
    pub id_source: ChoiceSource,
    pub name: Sourced<String>,
    pub limits: Option<Sourced<ChoiceLimits>>,
    pub tools: Option<Sourced<bool>>,
    pub reasoning: Option<Sourced<ReasoningSupport>>,
    pub input_modalities: Option<Sourced<Vec<Modality>>>,
    pub output_modalities: Option<Sourced<Vec<Modality>>>,
    pub release_date: Option<Sourced<String>>,
}

/// Builds choices from a successful provider listing or from the vendor's
/// cached catalog when `discovered` is `None`. Reads the cache once and
/// performs no network I/O. An empty discovered list yields no choices.
pub fn build_model_choices(
    vendor: &Vendor,
    discovered: Option<&[DiscoveredModel]>,
    catalog: &ModelsDevSource,
) -> Vec<ModelChoice> {
    let cached = vendor
        .catalog_id
        .map_or_else(Vec::new, |id| catalog.list_models(id));

    let mut choices: Vec<_> = match discovered {
        Some(models) => {
            let by_id: HashMap<_, _> = cached.iter().map(|model| (&model.id, model)).collect();
            let mut seen = HashSet::new();
            models
                .iter()
                .filter_map(|model| {
                    let catalog = by_id.get(&model.id).copied();
                    if !seen.insert(&model.id) || catalog.is_some_and(excluded_from_discovery) {
                        return None;
                    }
                    Some(model_choice(
                        &model.id,
                        ChoiceSource::Provider,
                        Some(model),
                        catalog,
                    ))
                })
                .collect()
        }
        None => cached
            .iter()
            .filter(|model| {
                model.tools == Some(true)
                    && model
                        .output_modalities
                        .as_ref()
                        .is_some_and(|output| output.contains(&Modality::Text))
            })
            .map(|model| model_choice(&model.id, ChoiceSource::Catalog, None, Some(model)))
            .collect(),
    };

    choices.sort_by(|a, b| {
        b.release_date
            .as_ref()
            .map(|date| &date.value)
            .cmp(&a.release_date.as_ref().map(|date| &date.value))
            .then_with(|| a.name.value.cmp(&b.name.value))
            .then_with(|| a.id.as_str().cmp(b.id.as_str()))
    });
    choices
}

fn excluded_from_discovery(model: &CatalogModel) -> bool {
    model.tools == Some(false)
        || model
            .output_modalities
            .as_ref()
            .is_some_and(|output| !output.contains(&Modality::Text))
}

fn model_choice(
    id: &ModelId,
    id_source: ChoiceSource,
    discovered: Option<&DiscoveredModel>,
    catalog: Option<&CatalogModel>,
) -> ModelChoice {
    let name = catalog
        .and_then(|model| model.name.clone())
        .map(|name| Sourced::new(name, ChoiceSource::Catalog))
        .or_else(|| {
            discovered
                .and_then(|model| model.display_name.clone())
                .map(|name| Sourced::new(name, ChoiceSource::Provider))
        })
        .unwrap_or_else(|| Sourced::new(id.as_str().to_owned(), ChoiceSource::ModelId));
    let limits = if let Some(model) = catalog {
        Some(Sourced::new(
            ChoiceLimits {
                context_tokens: Some(model.limits.context_tokens),
                max_input_tokens: Some(model.limits.max_input_tokens),
                max_output_tokens: Some(model.limits.max_output_tokens),
            },
            ChoiceSource::Catalog,
        ))
    } else {
        discovered
            .filter(|model| {
                model.context_tokens.is_some()
                    || model.max_input_tokens.is_some()
                    || model.max_output_tokens.is_some()
            })
            .map(|model| {
                Sourced::new(
                    ChoiceLimits {
                        context_tokens: model.context_tokens,
                        max_input_tokens: model.max_input_tokens,
                        max_output_tokens: model.max_output_tokens,
                    },
                    ChoiceSource::Provider,
                )
            })
    };
    ModelChoice {
        id: id.clone(),
        id_source,
        name,
        limits,
        tools: catalog
            .and_then(|model| model.tools)
            .map(|value| Sourced::new(value, ChoiceSource::Catalog)),
        reasoning: catalog
            .and_then(|model| model.reasoning)
            .map(|value| Sourced::new(value, ChoiceSource::Catalog)),
        input_modalities: catalog
            .and_then(|model| model.input_modalities.clone())
            .map(|value| Sourced::new(value, ChoiceSource::Catalog)),
        output_modalities: catalog
            .and_then(|model| model.output_modalities.clone())
            .map(|value| Sourced::new(value, ChoiceSource::Catalog)),
        release_date: catalog
            .and_then(|model| model.release_date.clone())
            .map(|value| Sourced::new(value, ChoiceSource::Catalog)),
    }
}

/// Resolves a selected vendor model offline. Explicit limits take precedence
/// over catalog limits, while catalog capabilities and their provenance
/// remain available. An unknown model requires explicit limits.
pub fn resolve_model_profile(
    vendor: &Vendor,
    model: &ModelId,
    catalog: &ModelsDevSource,
    explicit_limits: Option<ModelLimits>,
) -> Result<ResolvedModelProfile, ModelProfileError> {
    let mut layered = LayeredModelCatalog::new();
    if let Some(record) = vendor.catalog_id.and_then(|id| catalog.lookup(id, model)) {
        let source = StaticSource::new(catalog.name(), catalog.source())
            .for_provider(vendor.id)
            .with_model(model.as_str(), record);
        layered = layered.with_source(Arc::new(source));
    }
    if let Some(limits) = explicit_limits {
        let source = ExplicitSource::new()
            .with_model(model.as_str(), ModelRecord::new().with_limits(limits));
        layered = layered.with_source(Arc::new(source));
    }
    layered.resolve(vendor.id, model)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::models_dev::tests::discovery_fixture;
    use crate::vendors::{GOOGLE, LOCAL};
    use agent_runtime_core::catalog::{
        CatalogSource, FieldConfidence, ModelProfileErrorKind, ProfileField,
    };

    fn discovered(id: &str) -> DiscoveredModel {
        DiscoveredModel {
            id: ModelId::new(id),
            display_name: None,
            context_tokens: None,
            max_input_tokens: None,
            max_output_tokens: None,
        }
    }

    fn choice_ids(choices: &[ModelChoice]) -> Vec<&str> {
        choices.iter().map(|choice| choice.id.as_str()).collect()
    }

    #[test]
    fn discovery_controls_membership_and_preserves_known_facts() {
        let catalog = discovery_fixture();
        let models = [
            discovered("unknown-output"),
            discovered("unknown-tools"),
            DiscoveredModel {
                display_name: Some("Provider Alpha".into()),
                max_input_tokens: Some(7900),
                max_output_tokens: Some(900),
                ..discovered("chat-alpha")
            },
            DiscoveredModel {
                display_name: Some("Custom".into()),
                max_input_tokens: Some(2000),
                max_output_tokens: Some(500),
                ..discovered("custom-model")
            },
            discovered("chat-undated"),
            discovered("without-tools"),
            discovered("embedding"),
            discovered("manual-model"),
            discovered("chat-alpha"),
        ];
        let choices = build_model_choices(&GOOGLE, Some(&models), &catalog);
        assert_eq!(
            choice_ids(&choices),
            [
                "chat-alpha",
                "custom-model",
                "chat-undated",
                "manual-model",
                "unknown-output",
                "unknown-tools"
            ]
        );
        let alpha = &choices[0];
        assert_eq!(alpha.id_source, ChoiceSource::Provider);
        assert_eq!(
            alpha.name,
            Sourced::new("Alpha".into(), ChoiceSource::Catalog)
        );
        assert_eq!(
            alpha.limits,
            Some(Sourced::new(
                ChoiceLimits {
                    context_tokens: Some(8000),
                    max_input_tokens: Some(6000),
                    max_output_tokens: Some(1000),
                },
                ChoiceSource::Catalog
            ))
        );
        assert_eq!(
            alpha.reasoning,
            Some(Sourced::new(ReasoningSupport::Fixed, ChoiceSource::Catalog))
        );
        assert_eq!(alpha.tools, Some(Sourced::new(true, ChoiceSource::Catalog)));
        assert_eq!(
            alpha.input_modalities,
            Some(Sourced::new(
                vec![Modality::Text, Modality::Image],
                ChoiceSource::Catalog
            ))
        );
        assert_eq!(
            alpha.output_modalities,
            Some(Sourced::new(vec![Modality::Text], ChoiceSource::Catalog))
        );
        assert_eq!(
            alpha.release_date,
            Some(Sourced::new("2026-10-02".into(), ChoiceSource::Catalog))
        );
        let custom = &choices[1];
        assert_eq!(
            custom.name,
            Sourced::new("Custom".into(), ChoiceSource::Provider)
        );
        assert_eq!(
            custom.limits,
            Some(Sourced::new(
                ChoiceLimits {
                    context_tokens: None,
                    max_input_tokens: Some(2000),
                    max_output_tokens: Some(500),
                },
                ChoiceSource::Provider
            ))
        );
        assert!(custom.tools.is_none());
        assert!(custom.reasoning.is_none());
        let manual = &choices[3];
        assert_eq!(
            manual.name,
            Sourced::new("manual-model".into(), ChoiceSource::ModelId)
        );
        assert!(manual.limits.is_none());
    }

    #[test]
    fn fallback_requires_catalog_tools_and_text_output() {
        let catalog = discovery_fixture();
        let fallback = build_model_choices(&GOOGLE, None, &catalog);
        assert_eq!(
            choice_ids(&fallback),
            ["chat-alpha", "chat-zulu", "chat-older", "chat-undated"]
        );
        assert!(
            fallback
                .iter()
                .all(|model| model.id_source == ChoiceSource::Catalog)
        );
        assert!(build_model_choices(&GOOGLE, Some(&[]), &catalog).is_empty());
        assert!(build_model_choices(&LOCAL, None, &catalog).is_empty());
        let local = build_model_choices(&LOCAL, Some(&[discovered("chat-alpha")]), &catalog);
        assert_eq!(choice_ids(&local), ["chat-alpha"]);
        assert!(local[0].limits.is_none());
    }

    #[test]
    fn profile_preserves_provenance_and_explicit_limit_precedence() {
        let catalog = discovery_fixture();
        let model = ModelId::new("chat-alpha");
        let cached = resolve_model_profile(&GOOGLE, &model, &catalog, None).unwrap();
        assert_eq!(cached.provider, "google");
        assert_eq!(cached.model, model);
        assert_eq!(cached.limits, ModelLimits::new(8000, 6000, 1000));
        let override_limits = ModelLimits::new(5000, 4000, 500);
        let explicit =
            resolve_model_profile(&GOOGLE, &model, &catalog, Some(override_limits)).unwrap();
        assert_eq!(explicit.limits, override_limits);
        assert_eq!(explicit.capabilities.reasoning, ReasoningSupport::Fixed);
        assert_eq!(
            explicit.provenance[&ProfileField::MaxInputTokens].source,
            CatalogSource::Explicit
        );
        let capabilities = &explicit.provenance[&ProfileField::Capabilities];
        assert_eq!(capabilities.source, CatalogSource::CachedRemote);
        assert_eq!(capabilities.source_revision.as_deref(), Some("etag-1"));
    }

    #[test]
    fn unknown_models_require_explicit_limits() {
        let catalog = discovery_fixture();
        let model = ModelId::new("chat-alpha");
        let missing = resolve_model_profile(&LOCAL, &model, &catalog, None).unwrap_err();
        assert_eq!(missing.kind, ModelProfileErrorKind::UnknownModel);
        let limits = ModelLimits::new(5000, 4000, 500);
        let profile = resolve_model_profile(&LOCAL, &model, &catalog, Some(limits)).unwrap();
        assert_eq!(profile.provider, "local");
        assert_eq!(profile.limits, limits);
        assert_eq!(
            profile.provenance[&ProfileField::Capabilities].confidence,
            FieldConfidence::Fallback
        );
    }

    #[test]
    fn provider_reported_context_tokens_flow_into_custom_choices() {
        let catalog = discovery_fixture();
        let advertised = DiscoveredModel {
            context_tokens: Some(1_048_576),
            max_input_tokens: Some(1_048_576),
            max_output_tokens: Some(256_000),
            ..discovered("selected-large")
        };
        let choices = build_model_choices(&LOCAL, Some(&[advertised]), &catalog);
        assert_eq!(choices.len(), 1);
        assert_eq!(
            choices[0].limits,
            Some(Sourced::new(
                ChoiceLimits {
                    context_tokens: Some(1_048_576),
                    max_input_tokens: Some(1_048_576),
                    max_output_tokens: Some(256_000),
                },
                ChoiceSource::Provider
            ))
        );
    }
}
