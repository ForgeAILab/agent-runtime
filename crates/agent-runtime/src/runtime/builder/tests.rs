use super::*;
use agent_runtime_core::cancel::Cancellation;
use agent_runtime_core::catalog::ModelLimits;
use agent_runtime_core::grant::{
    GrantConstraints, SecurityCheckId, SecurityCheckOutcome, SecurityCheckRevision,
};
use agent_runtime_core::provider::{
    CacheResourceIdentity, CacheResourceOperationKind, ProviderCacheContract,
};
use agent_runtime_core::security::AuthorizationRequest;
use agent_runtime_core::tool::{InvocationContext, LegacyTool, ToolEffects, ToolOutcome};
use agent_runtime_provider::fake::FakeProvider;
use agent_runtime_registry::Permission;
use async_trait::async_trait;
use serde_json::{Value, json};

#[test]
fn hosted_tools_carries_the_host_declaration() {
    let builder = RuntimeBuilder::new(ModelId::new("fake"));
    assert!(builder.config.hosted_tools.is_empty());
    let tools = vec![HostedTool::WebSearch { max_uses: Some(5) }];
    let builder = builder.hosted_tools(tools.clone());
    assert_eq!(builder.config.hosted_tools, tools);
    assert!(
        builder
            .hosted_tools(Vec::new())
            .config
            .hosted_tools
            .is_empty()
    );
}

#[test]
fn context_policy_carries_the_host_image_window() {
    let policy = ContextPolicy::new(RegistryRevision::new("image-policy-1"), 64, 0)
        .with_image_window(agent_runtime_context::ImageWindow::new(10));
    let builder = RuntimeBuilder::new(ModelId::new("fake")).context_policy(policy);
    assert_eq!(
        builder.context_policy.unwrap().image_window,
        Some(agent_runtime_context::ImageWindow::new(10))
    );
}

fn profile() -> ResolvedModelProfile {
    ResolvedModelProfile::explicit(
        "fake",
        ModelId::new("fake"),
        ModelLimits::new(128_000, 128_000, 4_096),
    )
}

#[derive(Debug)]
struct MutatingTool;
#[async_trait]
impl LegacyTool for MutatingTool {
    fn name(&self) -> &str {
        "mutate"
    }
    fn description(&self) -> &str {
        "writes"
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object"})
    }
    fn effects(&self) -> ToolEffects {
        ToolEffects::new(vec![]).with_write("/ws/out")
    }
    async fn invoke_legacy(
        &self,
        _arguments: Value,
        _ctx: &InvocationContext,
    ) -> Result<ToolOutcome, RuntimeError> {
        Ok(ToolOutcome::text("wrote"))
    }
}

#[derive(Debug)]
struct PureTool;
#[async_trait]
impl LegacyTool for PureTool {
    fn name(&self) -> &str {
        "read"
    }
    fn description(&self) -> &str {
        "reads"
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object"})
    }
    fn effects(&self) -> ToolEffects {
        ToolEffects::new(vec![])
    }
    async fn invoke_legacy(
        &self,
        _arguments: Value,
        _ctx: &InvocationContext,
    ) -> Result<ToolOutcome, RuntimeError> {
        Ok(ToolOutcome::text("read"))
    }
}

#[derive(Debug)]
struct AlwaysAllowCheck {
    id: SecurityCheckId,
    revision: SecurityCheckRevision,
}
#[async_trait]
impl SecurityCheck for AlwaysAllowCheck {
    fn id(&self) -> &SecurityCheckId {
        &self.id
    }
    fn revision(&self) -> &SecurityCheckRevision {
        &self.revision
    }
    async fn evaluate(
        &self,
        _request: &AuthorizationRequest,
        _cancel: &Cancellation,
    ) -> SecurityCheckOutcome {
        SecurityCheckOutcome::Allow {
            constraints: GrantConstraints::unconstrained(),
        }
    }
}

#[derive(Debug)]
struct ScopedTool(ToolEffects);

#[async_trait]
impl Tool for ScopedTool {
    fn spec(&self) -> agent_runtime_core::tool::ToolSpec {
        agent_runtime_core::tool::ToolSpec::new(
            "scoped_writer",
            "declares configured scopes",
            json!({"type":"object"}),
            self.0.clone(),
        )
    }

    async fn invoke(
        &self,
        _prepared: agent_runtime_core::tool::PreparedToolCall,
        _ctx: &InvocationContext,
    ) -> Result<ToolOutcome, RuntimeError> {
        panic!("build must not invoke tools")
    }
}

#[derive(Debug)]
struct RootWorkspace(&'static str);

impl Workspace for RootWorkspace {
    fn root(&self) -> &str {
        self.0
    }

    fn contains(&self, path: &str) -> bool {
        path == self.0 || path.starts_with(&format!("{}/", self.0))
    }
}

fn scoped_builder(effects: ToolEffects) -> RuntimeBuilder {
    RuntimeBuilder::new(ModelId::new("fake"))
        .model_profile(profile())
        .provider(Arc::new(FakeProvider::text_reply("hi")))
        .tool(Arc::new(ScopedTool(effects)))
        .legacy_approval_authority()
}

#[test]
fn build_rejects_statically_declared_scope_outside_workspace_with_typed_tool_and_scope() {
    let error = scoped_builder(ToolEffects::read_only().with_write("/"))
        .workspace(Arc::new(RootWorkspace("/ws")))
        .build()
        .unwrap_err();
    assert_eq!(error.kind, agent_runtime_core::error::ErrorKind::Config);
    assert_eq!(
        error.class,
        FailureClass::InvalidToolWriteScope(Box::new(ToolWriteScopeViolation {
            tool: "scoped_writer".into(),
            scope: "/".into(),
            workspace: "/ws".into(),
        }))
    );
    assert_eq!(
        error.class.stage(),
        agent_runtime_core::error::FailureStage::PreProvider
    );
    assert!(!error.retryable);
    assert!(error.message.contains("scoped_writer"));
    assert!(
        error
            .message
            .contains("workspace violation: `/` is outside `/ws`")
    );
    // Structured host evidence also survives serialization.
    let wire = serde_json::to_value(&error).unwrap();
    let decoded: RuntimeError = serde_json::from_value(wire).unwrap();
    assert_eq!(decoded, error);
}

#[test]
fn build_rejects_invalid_static_scope_with_live_ability_routing() {
    let error = scoped_builder(ToolEffects::new(vec![]).with_write("/"))
        .live_ability_routing()
        .workspace(Arc::new(RootWorkspace("/ws")))
        .build()
        .unwrap_err();
    assert!(matches!(
        error.class,
        FailureClass::InvalidToolWriteScope(violation)
            if violation.tool == "scoped_writer" && violation.scope == "/"
    ));
}

#[test]
fn build_accepts_workspace_root_and_ordinary_in_workspace_scopes() {
    scoped_builder(
        ToolEffects::new(vec![])
            .with_write("/ws")
            .with_write("/ws/out"),
    )
    .workspace(Arc::new(RootWorkspace("/ws")))
    .build()
    .unwrap();
}

#[test]
fn build_validates_absolute_scopes_against_the_configured_workspace() {
    let effects = ToolEffects::new(vec![]).with_write("/ws/out");
    scoped_builder(effects.clone())
        .workspace(Arc::new(RootWorkspace("/ws")))
        .build()
        .unwrap();
    let error = scoped_builder(effects)
        .workspace(Arc::new(RootWorkspace("/other")))
        .build()
        .unwrap_err();
    assert!(matches!(
        error.class,
        FailureClass::InvalidToolWriteScope(violation)
            if violation.scope == "/ws/out"
    ));
}

#[test]
fn build_with_no_workspace_is_unaffected_by_static_write_scopes() {
    scoped_builder(ToolEffects::read_only().with_write("/"))
        .build()
        .unwrap();
}

#[test]
fn build_does_not_validate_host_or_external_conflict_scopes_as_workspace_paths() {
    scoped_builder(
        ToolEffects::new(vec![])
            .with_host_write("host-shell", "host:filesystem")
            .with_external_write("mcp:service"),
    )
    .workspace(Arc::new(DenyAllWorkspace))
    .build()
    .unwrap();
}

#[test]
fn build_rejects_static_write_scope_when_explicit_workspace_denies_every_path() {
    let error = scoped_builder(ToolEffects::new(vec![]).with_write("<none>"))
        .workspace(Arc::new(DenyAllWorkspace))
        .build()
        .unwrap_err();
    assert!(matches!(
        error.class,
        FailureClass::InvalidToolWriteScope(_)
    ));
}

#[test]
fn build_fails_when_effectful_tools_have_no_authoritative_coverage() {
    let err = RuntimeBuilder::new(ModelId::new("fake"))
        .model_profile(profile())
        .provider(Arc::new(FakeProvider::text_reply("hi")))
        .tool(Arc::new(MutatingTool))
        .build()
        .expect_err("an effectful tool with no authoritative coverage must fail to build");
    assert!(err.message.contains("mutate"));
    assert!(err.message.contains("legacy_approval_authority"));
    assert!(err.message.contains("security_check"));
}

#[test]
fn build_succeeds_with_only_authority_free_tools_and_no_security_check() {
    RuntimeBuilder::new(ModelId::new("fake"))
        .model_profile(profile())
        .provider(Arc::new(FakeProvider::text_reply("hi")))
        .tool(Arc::new(PureTool))
        .build()
        .expect("authority-free tools need no authoritative coverage");
}

#[cfg(not(feature = "external-agent-bridge"))]
#[test]
fn runtime_without_external_bridge_feature_keeps_the_default_build_path() {
    // The bridge is deliberately optional; this catches accidental
    // references to its socket/runtime dependencies from the default
    // runtime configuration.
    RuntimeBuilder::new(ModelId::new("fake"))
        .model_profile(profile())
        .provider(Arc::new(FakeProvider::text_reply("hi")))
        .build()
        .expect("the default runtime must build without the bridge feature");
}

#[test]
fn legacy_read_effect_requires_authoritative_coverage() {
    #[derive(Debug)]
    struct LegacyReader;
    #[async_trait]
    impl LegacyTool for LegacyReader {
        fn name(&self) -> &str {
            "legacy_read"
        }
        fn description(&self) -> &str {
            "reads an unspecified workspace resource"
        }
        fn input_schema(&self) -> Value {
            json!({"type":"object"})
        }
        fn effects(&self) -> ToolEffects {
            ToolEffects::read_only()
        }
        async fn invoke_legacy(
            &self,
            _arguments: Value,
            _ctx: &InvocationContext,
        ) -> Result<ToolOutcome, RuntimeError> {
            Ok(ToolOutcome::text("read"))
        }
    }

    let err = RuntimeBuilder::new(ModelId::new("fake"))
        .model_profile(profile())
        .provider(Arc::new(FakeProvider::text_reply("hi")))
        .tool(Arc::new(LegacyReader))
        .build()
        .expect_err("an unspecified legacy read must map to broad fs.read authority");
    assert!(err.message.contains("legacy_read"));
}

#[test]
fn build_succeeds_with_the_legacy_compatibility_opt_in() {
    RuntimeBuilder::new(ModelId::new("fake"))
        .model_profile(profile())
        .provider(Arc::new(FakeProvider::text_reply("hi")))
        .tool(Arc::new(MutatingTool))
        .legacy_approval_authority()
        .build()
        .expect("legacy_approval_authority() must satisfy the coverage gate");
}

#[test]
fn build_succeeds_with_a_host_registered_authoritative_check() {
    RuntimeBuilder::new(ModelId::new("fake"))
        .model_profile(profile())
        .provider(Arc::new(FakeProvider::text_reply("hi")))
        .tool(Arc::new(MutatingTool))
        .security_check(
            Arc::new(AlwaysAllowCheck {
                id: SecurityCheckId::new("host-check"),
                revision: SecurityCheckRevision::new("v1"),
            }),
            SecurityCheckMode::Authoritative,
            PermissionSet::single(Permission::FsWrite),
            ActionClass::new("test"),
        )
        .build()
        .expect("a host-registered authoritative check must satisfy the coverage gate");
}

#[test]
fn build_rejects_a_profile_for_a_different_loop_model() {
    let error = RuntimeBuilder::new(ModelId::new("loop-model"))
        .model_profile(ResolvedModelProfile::explicit(
            "fake",
            ModelId::new("profile-model"),
            ModelLimits::new(128_000, 128_000, 4_096),
        ))
        .provider(Arc::new(FakeProvider::text_reply("hi")))
        .build()
        .expect_err("a profile for another model must not drive this loop");
    assert!(error.message.contains("does not match"));
    assert!(error.message.contains("loop-model"));
}

#[test]
fn cache_capability_reconciliation_fails_closed_without_blocking_ordinary_provider_use() {
    let requested = ProviderCacheCapability::full(RegistryRevision::new("host-cache-1"), "fake");
    RuntimeBuilder::new(ModelId::new("fake"))
        .model_profile(profile())
        .provider(Arc::new(FakeProvider::text_reply("ordinary")))
        .cache_capability(requested.clone())
        .build()
        .expect("ordinary provider execution must remain buildable");
    let actual = Capabilities {
        cache: true,
        prompt_cache: agent_runtime_core::provider::PromptCacheControl::Implicit,
        ..Capabilities::basic_streaming()
    };
    let reconciled = reconcile_cache_capability(requested, "fake", Some(actual));
    assert!(!reconciled.supports_stable);
    assert_eq!(
        reconciled.contract.behavior,
        ProviderCacheBehavior::Unsupported
    );
}

#[test]
fn stable_cache_capability_requires_a_host_endpoint_partition() {
    let provider = Arc::new(FakeProvider::new(
        "fake",
        Capabilities {
            cache: true,
            prompt_cache: agent_runtime_core::provider::PromptCacheControl::Implicit,
            ..Capabilities::basic_streaming()
        },
        Vec::new(),
    ));
    let error = RuntimeBuilder::new(ModelId::new("fake"))
        .model_profile(profile())
        .provider(provider)
        .cache_capability(ProviderCacheCapability::from_control(
            RegistryRevision::new("stable-cache"),
            "fake",
            agent_runtime_core::provider::PromptCacheControl::Implicit,
        ))
        .build()
        .expect_err("stable provider cache identity needs a host partition");
    assert!(error.message.contains("endpoint identity"));
}

#[test]
fn cache_reconciliation_clears_resource_identity_without_explicit_resource_actions() {
    let resource = CacheResourceIdentity::new(
        agent_runtime_registry::Fingerprint::from_hex("0123456789abcdef0123456789abcdef"),
        RegistryRevision::new("resource-1"),
    );
    let mut requested_contract = ProviderCacheContract {
        behavior: ProviderCacheBehavior::ExplicitResource,
        ..ProviderCacheContract::default()
    };
    requested_contract
        .resource_operations
        .insert(CacheResourceOperationKind::Inspect);
    let requested = ProviderCacheCapability::from_contract(
        RegistryRevision::new("host-cache-1"),
        "fake",
        requested_contract.clone(),
    )
    .with_resource_identity(resource.clone());
    let actual = Capabilities {
        cache: true,
        prompt_cache: agent_runtime_core::provider::PromptCacheControl::Implicit,
        cache_contract: Some(ProviderCacheContract {
            behavior: ProviderCacheBehavior::ImplicitPrefix,
            ..ProviderCacheContract::default()
        }),
        ..Capabilities::basic_streaming()
    };
    let reconciled = reconcile_cache_capability(requested, "fake", Some(actual));
    assert!(reconciled.resource_identity.is_none());
    assert!(reconciled.contract.resource_operations.is_empty());
}

#[test]
fn cache_reconciliation_takes_trailing_system_placement_from_the_provider() {
    use agent_runtime_core::provider::TrailingSystemPlacement;

    let contract = ProviderCacheContract {
        behavior: ProviderCacheBehavior::ExplicitBreakpoint { max_breakpoints: 4 },
        ..ProviderCacheContract::default()
    };
    let actual = |placement| Capabilities {
        cache: true,
        prompt_cache: agent_runtime_core::provider::PromptCacheControl::Explicit {
            max_breakpoints: 4,
        },
        cache_contract: Some(ProviderCacheContract {
            trailing_system: placement,
            ..contract.clone()
        }),
        ..Capabilities::basic_streaming()
    };
    let requested = |placement| {
        ProviderCacheCapability::from_contract(
            RegistryRevision::new("host-cache-1"),
            "fake",
            ProviderCacheContract {
                trailing_system: placement,
                ..contract.clone()
            },
        )
    };

    let reconciled = reconcile_cache_capability(
        requested(TrailingSystemPlacement::Hoisted),
        "fake",
        Some(actual(TrailingSystemPlacement::InPlace)),
    );
    assert_eq!(
        reconciled.contract.trailing_system,
        TrailingSystemPlacement::InPlace
    );
    let reconciled = reconcile_cache_capability(
        requested(TrailingSystemPlacement::InPlace),
        "fake",
        Some(actual(TrailingSystemPlacement::Hoisted)),
    );
    assert_eq!(
        reconciled.contract.trailing_system,
        TrailingSystemPlacement::Hoisted,
        "a host cannot declare a rendering the adapter does not perform"
    );
}

#[test]
fn cache_reconciliation_clears_maintenance_without_stream_evidence() {
    let requested_contract = ProviderCacheContract {
        behavior: ProviderCacheBehavior::ImplicitPrefix,
        evidence: agent_runtime_core::provider::CacheEvidenceCapabilities {
            stream: true,
            ..Default::default()
        },
        maintenance: [agent_runtime_core::provider::ProviderAttemptPurpose::CacheKeepalive]
            .into_iter()
            .collect(),
        conformance: Some(agent_runtime_core::provider::SyntheticConformance::complete()),
        ..ProviderCacheContract::default()
    };
    let requested = ProviderCacheCapability::from_contract(
        RegistryRevision::new("host-cache-1"),
        "fake",
        requested_contract.clone(),
    );
    let actual_contract = ProviderCacheContract {
        evidence: agent_runtime_core::provider::CacheEvidenceCapabilities::default(),
        ..requested_contract
    };
    let actual = Capabilities {
        cache: true,
        cache_contract: Some(actual_contract),
        ..Capabilities::basic_streaming()
    };

    let reconciled = reconcile_cache_capability(requested, "fake", Some(actual));

    assert!(reconciled.contract.maintenance.is_empty());
    assert!(reconciled.contract.conformance.is_none());
    assert!(
        !reconciled.contract.supports_synthetic(
            agent_runtime_core::provider::ProviderAttemptPurpose::CacheKeepalive
        )
    );
}

#[test]
fn cache_reconciliation_clears_resource_actions_without_resource_evidence() {
    let mut requested_contract = ProviderCacheContract {
        behavior: ProviderCacheBehavior::ExplicitResource,
        evidence: agent_runtime_core::provider::CacheEvidenceCapabilities {
            resource_operations: true,
            ..Default::default()
        },
        ..ProviderCacheContract::default()
    };
    requested_contract
        .resource_operations
        .insert(CacheResourceOperationKind::Create);
    let requested = ProviderCacheCapability::from_contract(
        RegistryRevision::new("host-cache-1"),
        "fake",
        requested_contract.clone(),
    );
    let actual_contract = ProviderCacheContract {
        evidence: agent_runtime_core::provider::CacheEvidenceCapabilities::default(),
        ..requested_contract
    };
    let actual = Capabilities {
        cache: true,
        cache_contract: Some(actual_contract),
        ..Capabilities::basic_streaming()
    };

    let reconciled = reconcile_cache_capability(requested, "fake", Some(actual));

    assert!(reconciled.contract.resource_operations.is_empty());
    assert!(!reconciled.contract.evidence.resource_operations);
}
