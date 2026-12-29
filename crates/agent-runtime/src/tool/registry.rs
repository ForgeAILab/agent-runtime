//! The tool registry — a schema-validating specialization of the one registry.
//!
//! The name-conflict, ordering, and sealing mechanics live in the shared
//! [`agent_runtime_ability::Registry`] (a re-export of
//! `agent-runtime-registry`'s generic mechanism); this module layers the
//! tool-specific concerns on top: JSON-schema validation at registration and
//! per-call argument validation before a call is surfaced or invoked.
//! Registration stays fail-closed on name conflicts and insertion order is
//! preserved so advertisement and result ordering are deterministic. Tools are
//! held via [`ToolEntry`], a [`Named`](agent_runtime_ability::Named) wrapper —
//! the registry kernel's `Named` can't be implemented directly for the
//! foreign `Arc<dyn Tool>`.

use std::collections::BTreeMap;
use std::sync::Arc;

use agent_runtime_ability::{Registry, Sealed, ToolEntry};
use agent_runtime_core::content::ToolCall;
use agent_runtime_core::error::RuntimeError;
use agent_runtime_core::provider::{ProviderError, ProviderErrorKind, ToolSchema};
use agent_runtime_core::tool::{Tool, ToolSpec, provider_tool_name};

/// A mutable builder for a set of tools.
#[derive(Debug, Default)]
pub struct ToolRegistry {
    inner: Registry<ToolEntry>,
    // A name uniquely identifies the exact ToolEntry spec frozen at
    // registration. Never reread Tool::spec or compile at invocation time.
    validators: BTreeMap<String, Arc<jsonschema::Validator>>,
    // Provider wire name -> registered name. Two tools a provider would see
    // under one name are a conflict, the same as two tools with one name.
    provider_names: BTreeMap<String, String>,
}

impl ToolRegistry {
    /// A new, empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a tool. Fails with a
    /// [`agent_runtime_core::error::ErrorKind::Conflict`] error if the name, or
    /// the provider name it maps to, is already taken (the first registration
    /// wins) or a [`agent_runtime_core::error::ErrorKind::Config`] error if the
    /// tool's name is empty or its input schema is invalid.
    pub fn register(&mut self, tool: Arc<dyn Tool>) -> Result<(), RuntimeError> {
        let entry = ToolEntry::new(tool);
        let name = entry.spec().name.clone();
        let provider_name = provider_tool_name(&name);
        if provider_name == provider_tool_name(agent_runtime_core::content::REGISTRY_CALL) {
            return Err(RuntimeError::conflict(
                "registry.call is a protected runtime tool name",
            ));
        }
        if provider_name.is_empty() {
            return Err(RuntimeError::config("a tool has an empty name"));
        }
        match self.provider_names.get(&provider_name) {
            Some(existing) if existing != &name => {
                return Err(RuntimeError::conflict(format!(
                    "tools `{existing}` and `{name}` share the provider name `{provider_name}`"
                )));
            }
            _ => {}
        }
        let validator = jsonschema::validator_for(&entry.spec().input_schema).map_err(|error| {
            RuntimeError::config(format!(
                "tool `{name}` has an invalid input schema: {error}"
            ))
        })?;
        self.inner
            .register(entry)
            .map_err(|error| RuntimeError::conflict(error.to_string()))?;
        self.provider_names.insert(provider_name, name.clone());
        self.validators.insert(name, Arc::new(validator));
        Ok(())
    }

    /// Registers many tools, failing on the first conflict.
    pub fn register_all(
        &mut self,
        tools: impl IntoIterator<Item = Arc<dyn Tool>>,
    ) -> Result<(), RuntimeError> {
        for tool in tools {
            self.register(tool)?;
        }
        Ok(())
    }

    /// Freezes the registry.
    pub fn seal(self) -> SealedToolRegistry {
        SealedToolRegistry {
            inner: self.inner.seal(),
            validators: Arc::new(self.validators),
        }
    }
}

/// An immutable, shareable set of tools with deterministic ordering.
#[derive(Debug, Clone)]
pub struct SealedToolRegistry {
    inner: Sealed<ToolEntry>,
    validators: Arc<BTreeMap<String, Arc<jsonschema::Validator>>>,
}

impl SealedToolRegistry {
    /// An empty sealed registry.
    pub fn empty() -> Self {
        ToolRegistry::new().seal()
    }

    /// The number of tools.
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Whether the registry is empty.
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Looks up a tool by name (linear scan; order-preserving).
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.inner.get(name).map(|entry| entry.as_arc().clone())
    }

    /// Looks up the cached specification sealed with the registry.
    pub fn spec(&self, name: &str) -> Option<&ToolSpec> {
        self.inner.get(name).map(ToolEntry::spec)
    }

    /// Whether a tool with `name` is present.
    pub fn contains(&self, name: &str) -> bool {
        self.inner.contains(name)
    }

    /// Iterates tools in registration order.
    pub fn iter(&self) -> impl Iterator<Item = &Arc<dyn Tool>> {
        self.inner.iter().map(ToolEntry::as_arc)
    }

    /// The specs of all tools, in registration order.
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.inner
            .iter()
            .map(|entry| entry.spec().clone())
            .collect()
    }

    /// The provider-advertised schemas of all tools, in registration order.
    pub fn schemas(&self) -> Vec<ToolSchema> {
        self.inner
            .iter()
            .map(|entry| entry.spec().to_schema())
            .collect()
    }

    /// Provider schemas filtered by current host-interaction readiness.
    ///
    /// Implementations remain registered for exact checkpoint recovery even
    /// when their schema is omitted from a new provider request.
    pub fn schemas_with_interaction(&self, interaction_ready: bool) -> Vec<ToolSchema> {
        self.inner
            .iter()
            .filter(|entry| interaction_ready || !entry.as_arc().supports_interaction())
            .map(|entry| entry.spec().to_schema())
            .collect()
    }

    /// Validates already-canonical arguments against the exact frozen schema.
    /// Does not normalize; executor-owned normalization of new calls and
    /// approval edits precedes this validation-only boundary.
    pub fn validate_arguments(
        &self,
        name: &str,
        arguments: &serde_json::Value,
    ) -> Result<(), RuntimeError> {
        let Some(validator) = self.validators.get(name) else {
            return Err(RuntimeError::tool(format!(
                "tool `{name}` is not available"
            )));
        };
        validator.validate(arguments).map_err(|error| {
            let path = error.instance_path.to_string();
            let location = if path.is_empty() {
                String::new()
            } else {
                format!(" at {path}")
            };
            RuntimeError::tool(format!(
                "tool call `{name}` arguments do not match its input schema{location}: {error}"
            ))
        })
    }

    /// Rejects one assembled model call only when it is not a call at all.
    ///
    /// A registered tool's schema is a contract with the model, and breaking
    /// it -- a missing field, an extra property, a wrong type -- is the
    /// model's mistake to correct. The executor already answers such a call
    /// with a canonical tool error carrying the validator's own message, so
    /// the model reads what it got wrong and fixes it on the next step.
    /// Failing the stream instead destroys the turn over a mistake that was
    /// one step from repair, and a model that makes it deterministically --
    /// every retry re-sends the same extra property -- can never get past it.
    ///
    /// What does not survive is an argument payload the runtime cannot
    /// represent as arguments at all: a tool declaring object input whose
    /// call carries a bare scalar or array did not come from a model filling
    /// in a schema, it came from an assembler or a wire that lost the call.
    pub fn validate_call(&self, call: &ToolCall) -> Result<(), ProviderError> {
        let Some(spec) = self.spec(&call.name) else {
            // Unknown tools deliberately become canonical tool-error results;
            // only calls to registered schemas can claim validated arguments.
            return Ok(());
        };
        let expects_object = spec
            .input_schema
            .get("type")
            .and_then(serde_json::Value::as_str)
            == Some("object");
        if expects_object && !call.arguments.is_object() {
            return Err(ProviderError::new(
                ProviderErrorKind::MalformedStream,
                format!(
                    "tool call `{}` arguments are not an object, which its input schema requires",
                    call.name
                ),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_runtime_core::error::ErrorKind;
    use agent_runtime_core::tool::{InvocationContext, LegacyTool, ToolEffects, ToolOutcome};
    use async_trait::async_trait;
    use serde_json::{Value, json};

    #[derive(Debug)]
    struct Noop(&'static str);
    #[async_trait]
    impl LegacyTool for Noop {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "noop"
        }
        fn input_schema(&self) -> Value {
            json!({"type": "object"})
        }
        fn effects(&self) -> ToolEffects {
            ToolEffects::new(vec![])
        }
        async fn invoke_legacy(
            &self,
            _arguments: Value,
            _ctx: &InvocationContext,
        ) -> Result<ToolOutcome, RuntimeError> {
            Ok(ToolOutcome::text("ok"))
        }
    }

    /// A tool with a closed schema, the shape every Forge operation tool
    /// advertises.
    #[derive(Debug)]
    struct Strict(&'static str);
    #[async_trait]
    impl LegacyTool for Strict {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "strict"
        }
        fn input_schema(&self) -> Value {
            json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"],
                "additionalProperties": false,
            })
        }
        fn effects(&self) -> ToolEffects {
            ToolEffects::new(vec![])
        }
        async fn invoke_legacy(
            &self,
            _arguments: Value,
            _ctx: &InvocationContext,
        ) -> Result<ToolOutcome, RuntimeError> {
            Ok(ToolOutcome::text("ok"))
        }
    }

    #[test]
    fn duplicate_names_are_rejected() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(Noop("read"))).unwrap();
        let err = reg.register(Arc::new(Noop("read"))).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Conflict);
    }

    #[test]
    fn names_sharing_a_provider_name_are_rejected() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(Noop("memory.search"))).unwrap();
        let err = reg.register(Arc::new(Noop("memory_search"))).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Conflict);
        assert!(err.message.contains("memory.search"), "{err}");
        assert!(err.message.contains("memory_search"), "{err}");
        let err = reg.register(Arc::new(Noop(""))).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Config);
    }

    #[test]
    fn registration_order_is_preserved() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(Noop("a"))).unwrap();
        reg.register(Arc::new(Noop("b"))).unwrap();
        reg.register(Arc::new(Noop("c"))).unwrap();
        let sealed = reg.seal();
        let names: Vec<String> = sealed.iter().map(|t| t.spec().name).collect();
        assert_eq!(names, ["a", "b", "c"]);
        assert!(sealed.contains("b"));
    }

    #[test]
    fn a_call_whose_arguments_are_not_an_object_is_a_malformed_stream() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(Noop("read"))).unwrap();
        let sealed = reg.seal();
        let call = agent_runtime_core::content::ToolCall {
            id: agent_runtime_core::ids::ToolCallId::new("c1"),
            name: "read".into(),
            arguments: json!("wrong"),
        };
        let error = sealed.validate_call(&call).unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::MalformedStream);
    }

    /// Arguments shaped like arguments pass this boundary even when they
    /// break the schema: the executor answers them with a tool error the
    /// model can correct, instead of the stream failing the whole turn.
    #[test]
    fn a_schema_violation_is_left_for_the_executor_to_answer() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(Strict("write"))).unwrap();
        let sealed = reg.seal();
        let call = agent_runtime_core::content::ToolCall {
            id: agent_runtime_core::ids::ToolCallId::new("c2"),
            name: "write".into(),
            arguments: json!({"path": "a.txt", "action": "write"}),
        };

        assert!(sealed.validate_call(&call).is_ok());
        let rejected = sealed
            .validate_arguments("write", &call.arguments)
            .expect_err("the executor's own validation still rejects it");
        assert!(
            rejected.message.contains("'action' was unexpected"),
            "the model is told exactly what to fix: {}",
            rejected.message
        );
    }

    #[derive(Debug)]
    struct SchemaTool {
        schema: std::sync::Mutex<Value>,
    }

    #[async_trait]
    impl Tool for SchemaTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec::new(
                "frozen",
                "schema fixture",
                self.schema.lock().unwrap().clone(),
                ToolEffects::new(vec![]),
            )
        }
        async fn invoke(
            &self,
            prepared: agent_runtime_core::tool::PreparedToolCall,
            _ctx: &InvocationContext,
        ) -> Result<ToolOutcome, RuntimeError> {
            Ok(ToolOutcome::json(prepared.into_arguments()))
        }
    }

    #[test]
    fn cached_validator_tracks_frozen_schema_and_is_shared_by_clones() {
        let schema = json!({"type":"object", "properties":{"path":{"type":"string"}}, "required":["path"], "additionalProperties":false});
        let tool = Arc::new(SchemaTool {
            schema: std::sync::Mutex::new(schema.clone()),
        });
        let mut registry = ToolRegistry::new();
        registry.register(tool.clone()).unwrap();
        *tool.schema.lock().unwrap() = json!({"type":"object"});
        // A conflicting registration must not replace the frozen validator.
        assert_eq!(
            registry.register(tool.clone()).unwrap_err().kind,
            ErrorKind::Conflict
        );
        let sealed = registry.seal();
        let cloned = sealed.clone();
        assert!(Arc::ptr_eq(&sealed.validators, &cloned.validators));
        assert!(Arc::ptr_eq(
            &sealed.validators["frozen"],
            &cloned.validators["frozen"]
        ));
        for registry in [&sealed, &cloned] {
            assert_eq!(registry.schemas()[0].input_schema, schema);
            assert!(
                registry
                    .validate_arguments("frozen", &json!({"path":"a"}))
                    .is_ok()
            );
            assert!(registry.validate_arguments("frozen", &json!({})).is_err());
            assert!(
                registry
                    .validate_arguments("frozen", &json!({"parameters":{"path":"a"}}))
                    .is_err()
            );
        }
        // A replacement registry compiles its new exact spec independently.
        let mut replacement = ToolRegistry::new();
        replacement.register(tool).unwrap();
        assert!(
            replacement
                .seal()
                .validate_arguments("frozen", &json!({}))
                .is_ok()
        );
    }

    #[test]
    fn invalid_schema_registration_does_not_reserve_a_name_or_validator() {
        let tool = Arc::new(SchemaTool {
            schema: std::sync::Mutex::new(json!({"type":"invalid"})),
        });
        let mut registry = ToolRegistry::new();
        assert_eq!(
            registry.register(tool.clone()).unwrap_err().kind,
            ErrorKind::Config
        );
        assert!(registry.validators.is_empty());
        *tool.schema.lock().unwrap() = json!({"type":"object"});
        registry.register(tool).unwrap();
        let sealed = registry.seal();
        assert_eq!(sealed.len(), 1);
        assert!(sealed.validate_arguments("frozen", &json!({})).is_ok());
    }
}
