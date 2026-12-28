//! The runtime builder.
//!
//! Collects host-injected services and neutral loop configuration, then
//! produces an immutable, shareable [`Runtime`]. Missing optional services get
//! fail-closed defaults: no approval policy → [`UnavailableApproval`]; no
//! workspace → [`DenyAllWorkspace`]; no observers → none.

use std::num::NonZeroUsize;

use agent_runtime_registry::RegistryId;

use std::sync::Arc;

use agent_runtime_ability::activation::{ActivationContext, ActivationPolicy, FailClosedPolicy};
use agent_runtime_ability::{Ability, AbilityDescriptor};
use agent_runtime_context::budget::{ContextBudget, ContextPolicy};
use agent_runtime_context::cache::ProviderCacheCapability;
use agent_runtime_context::compaction::StructuralCompactor;
use agent_runtime_context::sizing::{CharRatioSizer, RequestSizer};
use agent_runtime_core::approval::{ApprovalPolicy, UnavailableApproval};
use agent_runtime_core::catalog::{ModelCatalog, ResolvedModelProfile};
use agent_runtime_core::check_set::{ActionClass, EnforcementLimits, SecurityCheckSetBuilder};
use agent_runtime_core::checkpoint::CheckpointStore;
use agent_runtime_core::clock::{Clock, SystemClock};
use agent_runtime_core::compat::LegacyApprovalAuthority;
use agent_runtime_core::error::{FailureClass, RuntimeError, ToolWriteScopeViolation};
use agent_runtime_core::grant::{SecurityCheck, SecurityCheckMode};
use agent_runtime_core::ids::TenantId;
use agent_runtime_core::interaction::{InteractionBroker, UnavailableInteractionBroker};
use agent_runtime_core::observer::EventObserver;
use agent_runtime_core::provider::{
    CacheEndpointIdentity, Capabilities, HostedTool, ModelId, Provider, ProviderCacheBehavior,
    ReasoningConfig, StructuredOutputConfig,
};
use agent_runtime_core::security::{PermissionSet, SecuritySubject};
use agent_runtime_core::store::{SecretStore, SessionStore};
use agent_runtime_core::tool::Tool;
use agent_runtime_core::workspace::{DenyAllWorkspace, Workspace};
use agent_runtime_registry::RegistryRevision;

use crate::agent::planning::{RunPlanner, RunRevisions};
use crate::cache::CacheMechanism;

use crate::agent::config::{DowngradePolicy, LoopConfig};
use crate::agent::driver::Driver;
use crate::capability::{ActivationBudget, CapabilityResolver};
use crate::harness::{
    ContextContributor, HarnessPipelineBuilder, HistoryProjector, LCM_COMPONENT_ID, LcmCoordinator,
    LiveAbilityRuntime, ModelInterceptor, SEMANTIC_SUMMARY_COMPONENT_ID,
    SemanticSummaryCoordinator, ToolOutputProcessor, ToolViewResolver, TurnCommitHook,
};
use crate::hub::ScopeInputs;
use crate::provider::retry::RetryPolicy;
use crate::runtime::engine::{ActiveSessionRegistry, Runtime, RuntimeShared};
use crate::tool::registry::ToolRegistry;
use crate::tool::scheduler::ConflictPolicy;
use crate::tool::{SecurityConfig, ToolExecutor};

/// Host-owned per-request working set, independent of the provider window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkingSetPolicy {
    /// LCM pressure target, including measured fixed request overhead.
    pub target_tokens: u32,
    /// Hard input ceiling enforced by the authoritative planner.
    pub hard_tokens: u32,
}

impl WorkingSetPolicy {
    /// Checks positive ordered limits. Provider limits still take precedence.
    pub fn validate(&self) -> Result<(), RuntimeError> {
        if self.target_tokens == 0 || self.target_tokens > self.hard_tokens {
            return Err(RuntimeError::config(
                "working set requires 0 < target_tokens <= hard_tokens",
            ));
        }
        Ok(())
    }
}

/// Builds a [`Runtime`] from host services and configuration.
#[derive(Debug)]
pub struct RuntimeBuilder {
    provider: Option<Arc<dyn Provider>>,
    fallback_routes: Vec<crate::runtime::ModelRoute>,
    first_response_timeout_ms: Option<u64>,
    tools: Vec<Arc<dyn Tool>>,
    approval: Option<Arc<dyn ApprovalPolicy>>,
    workspace: Option<Arc<dyn Workspace>>,
    session_store: Option<Arc<dyn SessionStore>>,
    checkpoint_store: Option<Arc<dyn CheckpointStore>>,
    secret_store: Option<Arc<dyn SecretStore>>,
    observers: Vec<Arc<dyn EventObserver>>,
    clock: Arc<dyn Clock>,
    config: LoopConfig,
    event_buffer: usize,
    shutdown_timeout_ms: u64,
    injection_queue_limit: usize,
    provider_name: Option<String>,
    model_profile: Option<ResolvedModelProfile>,
    model_catalog: Option<Arc<dyn ModelCatalog>>,
    sizer: Option<Arc<dyn RequestSizer>>,
    context_policy: Option<ContextPolicy>,
    compactor: Option<StructuralCompactor>,
    cache_capability: Option<ProviderCacheCapability>,
    cache_endpoint_identity: Option<CacheEndpointIdentity>,
    revisions: RunRevisions,
    security_checks: Vec<(
        Arc<dyn SecurityCheck>,
        SecurityCheckMode,
        PermissionSet,
        ActionClass,
    )>,
    has_authoritative_check: bool,
    legacy_approval_authority: bool,
    enforcement_limits: Option<EnforcementLimits>,
    security_subject: Option<SecuritySubject>,
    tenant: Option<TenantId>,
    interaction_broker: Arc<dyn InteractionBroker>,
    allow_child_interaction: bool,
    return_child_interactions_to_parent: bool,
    read_only_tool_names: std::collections::BTreeSet<String>,
    live_ability_routing: bool,
    abilities: Vec<Arc<dyn Ability>>,
    tool_descriptor_overrides: Vec<AbilityDescriptor>,
    scope_inputs: ScopeInputs,
    capability_resolver: Arc<CapabilityResolver>,
    activation_policy: Arc<dyn ActivationPolicy>,
    activation_context: ActivationContext,
    activation_budget: Option<ActivationBudget>,
    pinned_abilities: Vec<RegistryId>,
    /// When set, every turn is executed by this backend instead of the
    /// provider/tool loop.
    #[cfg(feature = "external-agent")]
    external_agent: Option<Arc<dyn crate::agent::external::ExternalAgentBackend>>,
    #[cfg(feature = "external-agent")]
    external_capabilities: crate::agent::external::ExternalCapabilities,
    #[cfg(feature = "external-agent")]
    external_excluded_tools: Vec<String>,
    harness: HarnessPipelineBuilder,
    lcm: Option<Arc<LcmCoordinator>>,
    working_set: Option<WorkingSetPolicy>,
    soft_on_turn_boundary: bool,
    manifest_window: NonZeroUsize,
}

impl RuntimeBuilder {
    /// Adds ordered, preflighted model bindings for ordinary turn fallback.
    /// The optional startup budget includes all retries of one model request.
    pub fn model_fallbacks(
        mut self,
        routes: Vec<crate::runtime::ModelRoute>,
        first_response_timeout_ms: Option<u64>,
    ) -> Self {
        self.fallback_routes = routes;
        self.first_response_timeout_ms = first_response_timeout_ms;
        self
    }

    /// A builder targeting `model`.
    pub fn new(model: ModelId) -> Self {
        Self {
            #[cfg(feature = "external-agent")]
            external_agent: None,
            #[cfg(feature = "external-agent")]
            external_capabilities: Default::default(),
            #[cfg(feature = "external-agent")]
            external_excluded_tools: Vec::new(),
            provider: None,
            fallback_routes: Vec::new(),
            first_response_timeout_ms: None,
            tools: Vec::new(),
            approval: None,
            workspace: None,
            session_store: None,
            checkpoint_store: None,
            secret_store: None,
            observers: Vec::new(),
            clock: Arc::new(SystemClock),
            config: LoopConfig::new(model),
            // A single socket read's SSE decode can burst over a thousand
            // provider deltas within one millisecond (measured from real
            // session journals). Even with delta coalescing shrinking event
            // count, a lagged subscriber silently drops events past this
            // capacity (see `emitter.rs`'s `RecvError::Lagged` handling), so
            // the default has headroom above the largest measured burst.
            event_buffer: 8192,
            shutdown_timeout_ms: 5_000,
            injection_queue_limit: 64,
            provider_name: None,
            model_profile: None,
            model_catalog: None,
            sizer: None,
            context_policy: None,
            compactor: None,
            cache_capability: None,
            cache_endpoint_identity: None,
            revisions: RunRevisions::empty(),
            security_checks: Vec::new(),
            has_authoritative_check: false,
            legacy_approval_authority: false,
            enforcement_limits: None,
            security_subject: None,
            tenant: None,
            interaction_broker: Arc::new(UnavailableInteractionBroker),
            allow_child_interaction: false,
            return_child_interactions_to_parent: false,
            read_only_tool_names: std::collections::BTreeSet::new(),
            live_ability_routing: false,
            abilities: Vec::new(),
            tool_descriptor_overrides: Vec::new(),
            scope_inputs: ScopeInputs::new(),
            capability_resolver: Arc::new(CapabilityResolver::new()),
            activation_policy: Arc::new(FailClosedPolicy),
            activation_context: ActivationContext::new(),
            activation_budget: None,
            pinned_abilities: Vec::new(),
            harness: HarnessPipelineBuilder::new(),
            lcm: None,
            working_set: None,
            soft_on_turn_boundary: false,
            manifest_window: crate::runtime::manifests::DEFAULT_MANIFEST_WINDOW,
        }
    }

    /// Sets an explicit model profile — the highest-precedence source of the
    /// limits every request is planned against.
    ///
    /// Either this or [`RuntimeBuilder::model_catalog`] is **required**:
    /// planning a request without resolvable limits would mean guessing a
    /// context window, so [`RuntimeBuilder::build`] fails instead.
    pub fn model_profile(mut self, profile: ResolvedModelProfile) -> Self {
        self.model_profile = Some(profile);
        self
    }

    /// Sets the model catalog used to resolve the target model's profile.
    /// An explicit [`RuntimeBuilder::model_profile`] takes precedence.
    pub fn model_catalog(mut self, catalog: Arc<dyn ModelCatalog>) -> Self {
        self.model_catalog = Some(catalog);
        self
    }

    /// Names the serving provider, for catalog lookup and run manifests.
    ///
    /// Optional: an explicit [`RuntimeBuilder::model_profile`] already names
    /// its provider, and that name is used when this is not set.
    pub fn provider_name(mut self, name: impl Into<String>) -> Self {
        self.provider_name = Some(name.into());
        self
    }

    /// Overrides the request sizer. Defaults to the deterministic
    /// [`CharRatioSizer`], which reports `Estimated` confidence.
    pub fn request_sizer(mut self, sizer: Arc<dyn RequestSizer>) -> Self {
        self.sizer = Some(sizer);
        self
    }

    /// Sets the context policy (reserves, the capability sub-budget, and the
    /// optional image window). Use [`ContextPolicy::with_image_window`] to
    /// configure request image projection.
    pub fn context_policy(mut self, policy: ContextPolicy) -> Self {
        self.context_policy = Some(policy);
        self
    }

    /// Sets provider-hosted tools for the agent's own model turns. Synthetic
    /// maintenance and dedicated summary requests do not inherit them.
    pub fn hosted_tools(mut self, tools: Vec<HostedTool>) -> Self {
        self.config.hosted_tools = tools;
        self
    }

    /// Attaches a semantic compactor. Without one, a plan that exceeds its
    /// budget fails rather than being silently reduced.
    pub fn compactor(mut self, compactor: StructuralCompactor) -> Self {
        self.compactor = Some(compactor);
        self
    }

    /// Declares what prompt caching the provider actually supports. Defaults
    /// to none, so an unsupported hint is reported rather than assumed.
    pub fn cache_capability(mut self, capability: ProviderCacheCapability) -> Self {
        self.cache_capability = Some(capability);
        self
    }

    /// Supplies the host-owned opaque endpoint/tenant partition identity used
    /// for provider prompt-cache keys. URLs, credentials, and raw tenant
    /// labels never enter Runtime state.
    pub fn cache_endpoint_identity(mut self, identity: CacheEndpointIdentity) -> Self {
        self.cache_endpoint_identity = Some(identity);
        self
    }

    /// Sets the run-scoped registry, view, and activation fingerprints folded
    /// into every plan fingerprint this runtime produces.
    pub fn run_revisions(mut self, revisions: RunRevisions) -> Self {
        self.revisions = revisions;
        self
    }

    /// Sets the provider (required).
    pub fn provider(mut self, provider: Arc<dyn Provider>) -> Self {
        self.provider = Some(provider);
        self
    }

    /// Registers a tool (conflicts are reported at [`RuntimeBuilder::build`]).
    pub fn tool(mut self, tool: Arc<dyn Tool>) -> Self {
        self.tools.push(tool);
        self
    }

    /// Registers many tools.
    pub fn tools(mut self, tools: impl IntoIterator<Item = Arc<dyn Tool>>) -> Self {
        self.tools.extend(tools);
        self
    }

    /// Enables session-scoped descriptor retrieval and activation for the
    /// registered tool surface.
    ///
    /// Existing hosts remain on the legacy all-tools-visible path until they
    /// opt in here or register an ability/descriptor override.
    pub fn live_ability_routing(mut self) -> Self {
        self.live_ability_routing = true;
        self
    }

    /// Registers a non-tool ability for live retrieval and activation.
    pub fn ability(mut self, ability: Arc<dyn Ability>) -> Self {
        self.live_ability_routing = true;
        self.abilities.push(ability);
        self
    }

    /// Replaces the generic descriptor synthesized for the executable tool
    /// with exact host-authored retrieval, risk, cost, and permission
    /// metadata. The descriptor id must be `tool:<registered-name>`.
    pub fn tool_ability_descriptor(mut self, descriptor: AbilityDescriptor) -> Self {
        self.live_ability_routing = true;
        self.tool_descriptor_overrides.push(descriptor);
        self
    }

    /// Sets the immutable host scope used to derive each session ability view.
    pub fn scope_inputs(mut self, inputs: ScopeInputs) -> Self {
        self.live_ability_routing = true;
        self.scope_inputs = inputs;
        self
    }

    /// Pins core abilities in every authorized session's first activation epoch.
    /// Unknown or scope-denied ids are skipped. Pins spend tokens, not candidate slots.
    pub fn pinned_abilities(mut self, ids: impl IntoIterator<Item = RegistryId>) -> Self {
        self.pinned_abilities.extend(ids);
        if !self.pinned_abilities.is_empty() {
            self.live_ability_routing = true;
        }
        self
    }

    /// Sets the deterministic capability resolver.
    pub fn capability_resolver(mut self, resolver: Arc<CapabilityResolver>) -> Self {
        self.live_ability_routing = true;
        self.capability_resolver = resolver;
        self
    }

    /// Sets activation authorization policy. Invocation authorization remains
    /// a separate mandatory boundary.
    pub fn activation_policy(mut self, policy: Arc<dyn ActivationPolicy>) -> Self {
        self.live_ability_routing = true;
        self.activation_policy = policy;
        self
    }

    /// Sets readiness, denial, and dependency facts used at activation time.
    pub fn activation_context(mut self, context: ActivationContext) -> Self {
        self.live_ability_routing = true;
        self.activation_context = context;
        self
    }

    /// Routes every turn to an installed external agent instead of the
    /// provider/tool loop.
    ///
    /// The provider remains required: it supplies model identity and
    /// capability resolution that the rest of the runtime still consults.
    /// It is simply never called to produce a turn.
    #[cfg(feature = "external-agent")]
    pub fn external_agent(
        mut self,
        backend: Arc<dyn crate::agent::external::ExternalAgentBackend>,
    ) -> Self {
        self.external_agent = Some(backend);
        self
    }

    /// Skills, MCP servers, and tool policy injected into every external
    /// turn. Validated at [`build`](Self::build); a runtime without an
    /// external agent rejects a non-empty value rather than ignoring it.
    #[cfg(feature = "external-agent")]
    pub fn external_capabilities(
        mut self,
        capabilities: crate::agent::external::ExternalCapabilities,
    ) -> Self {
        self.external_capabilities = capabilities;
        self
    }

    /// Omits these tool names from external turns. Provider turns are unaffected.
    #[cfg(feature = "external-agent")]
    pub fn external_excluded_tools(
        mut self,
        names: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.external_excluded_tools = names.into_iter().map(Into::into).collect();
        self
    }

    /// Caps initial and on-demand activation schema cost and cardinality.
    pub fn activation_budget(mut self, budget: ActivationBudget) -> Self {
        self.live_ability_routing = true;
        self.activation_budget = Some(budget);
        self
    }

    /// Adds a session ability-view narrowing component.
    pub fn tool_view_resolver(mut self, component: Arc<dyn ToolViewResolver>) -> Self {
        self.live_ability_routing = true;
        self.harness.tool_view_resolver(component);
        self
    }

    /// Adds the one protected history projector.
    ///
    /// The same component will commonly also be registered as a
    /// [`TurnCommitHook`] so model/storage work happens at a durable boundary
    /// and provider planning only projects already-checkpointed state.
    pub fn history_projector(mut self, component: Arc<dyn HistoryProjector>) -> Self {
        self.harness.history_projector(component);
        self
    }

    /// Registers one LCM coordinator as both the protected history projector
    /// and turn-commit hook. The exact same coordinator allocation is retained
    /// in the runtime's shared composition for resume/import integration.
    ///
    /// Registration remains explicit: calling this more than once, or pairing
    /// it with another history projector, is rejected when the harness
    /// pipeline is sealed rather than silently composing two histories.
    pub fn lcm(mut self, coordinator: Arc<LcmCoordinator>) -> Self {
        if let Some(previous) = self.lcm.as_ref() {
            // Preserve duplicate-registration rejection when the configured
            // coordinator is installed at build time.
            self.harness.history_projector(previous.clone());
            self.harness.turn_commit_hook(previous.clone());
        }
        self.lcm = Some(coordinator);
        self
    }

    /// Registers the flat semantic-summary coordinator as the protected
    /// history projector and turn-commit hook.
    ///
    /// Building rejects composition with LCM or `soft_on_turn_boundary(true)`.
    pub fn semantic_summary(mut self, coordinator: Arc<SemanticSummaryCoordinator>) -> Self {
        self.harness.history_projector(coordinator.clone());
        self.harness.turn_commit_hook(coordinator);
        self
    }

    /// Sets an optional pressure target and hard provider-input ceiling.
    pub fn working_set_policy(mut self, policy: WorkingSetPolicy) -> Self {
        self.working_set = Some(policy);
        self
    }

    /// Attempts durable soft LCM compaction after each completed turn.
    /// Queued turns retain priority through the existing idle admission gate.
    pub fn soft_on_turn_boundary(mut self, enabled: bool) -> Self {
        self.soft_on_turn_boundary = enabled;
        self
    }

    /// Adds an authoritative context contributor.
    pub fn context_contributor(mut self, component: Arc<dyn ContextContributor>) -> Self {
        self.harness.context_contributor(component);
        self
    }

    /// Adds a bounded provider-option interceptor.
    pub fn model_interceptor(mut self, component: Arc<dyn ModelInterceptor>) -> Self {
        self.harness.model_interceptor(component);
        self
    }

    /// Adds an exact pre-bounding tool-output processor.
    pub fn tool_output_processor(mut self, component: Arc<dyn ToolOutputProcessor>) -> Self {
        self.harness.tool_output_processor(component);
        self
    }

    /// Adds a post-turn state commit hook.
    pub fn turn_commit_hook(mut self, component: Arc<dyn TurnCommitHook>) -> Self {
        self.harness.turn_commit_hook(component);
        self
    }

    /// Sets the approval policy.
    pub fn approval(mut self, approval: Arc<dyn ApprovalPolicy>) -> Self {
        self.approval = Some(approval);
        self
    }

    /// Sets the workspace boundary.
    pub fn workspace(mut self, workspace: Arc<dyn Workspace>) -> Self {
        self.workspace = Some(workspace);
        self
    }

    /// Registers a host-supplied [`SecurityCheck`] under an explicit
    /// [`SecurityCheckMode`], host-assigned [`PermissionSet`] coverage, and
    /// [`ActionClass`] — mirrors
    /// [`SecurityCheckSetBuilder::register`]'s own signature and host-assigns-
    /// coverage discipline. At least one `Authoritative` registration, from
    /// this method or from [`RuntimeBuilder::legacy_approval_authority`], is
    /// what lets [`RuntimeBuilder::build`] proceed when any registered tool
    /// declares effects requiring authorization; see that method's doc
    /// comment.
    pub fn security_check(
        mut self,
        check: Arc<dyn SecurityCheck>,
        mode: SecurityCheckMode,
        coverage: PermissionSet,
        action_class: ActionClass,
    ) -> Self {
        if mode == SecurityCheckMode::Authoritative {
            self.has_authoritative_check = true;
        }
        self.security_checks
            .push((check, mode, coverage, action_class));
        self
    }

    /// Sets the host-configured ceilings the composed `SecurityCheckSet`
    /// enforces. Defaults to [`EnforcementLimits::default`] when unset.
    pub fn enforcement_limits(mut self, limits: EnforcementLimits) -> Self {
        self.enforcement_limits = Some(limits);
        self
    }

    /// Sets the security subject every request this runtime's executor
    /// authorizes is attributed to. Every session this runtime starts shares
    /// it; per-session/per-user subject distinction is registry-routing
    /// work (`tasks.md` 2.3), not something this builder invents. Defaults
    /// to a fixed placeholder subject when unset.
    pub fn security_subject(mut self, subject: SecuritySubject) -> Self {
        self.security_subject = Some(subject);
        self
    }

    /// Sets the tenant every request this runtime's executor authorizes is
    /// scoped to. Defaults to a fixed placeholder tenant when unset.
    pub fn tenant(mut self, tenant: TenantId) -> Self {
        self.tenant = Some(tenant);
        self
    }

    /// Opts into [`LegacyApprovalAuthority`], the shipped, named migration
    /// aid that reproduces the pre-existing mandatory-approval behavior for
    /// mutating, process-spawning, and network-effect tools without
    /// expressing any new policy of its own. See that type's own doc
    /// comment for exactly what it does and does not grant, and
    /// [`RuntimeBuilder::build`]'s doc comment for why a host must call this
    /// or register its own authoritative check.
    pub fn legacy_approval_authority(mut self) -> Self {
        self.legacy_approval_authority = true;
        self
    }

    /// Retains the newest positive finite number of planned-step manifests.
    /// Defaults to 32; delegated children inherit this setting. Evicted
    /// diagnostics require a host archive for historical equivalent replay.
    pub fn manifest_window(mut self, window: NonZeroUsize) -> Self {
        self.manifest_window = window;
        self
    }

    /// Sets the session store.
    pub fn session_store(mut self, store: Arc<dyn SessionStore>) -> Self {
        self.session_store = Some(store);
        self
    }

    /// Sets the protected exact-turn checkpoint store.
    ///
    /// Unlike [`RuntimeBuilder::session_store`], this store may receive raw
    /// provider requests, prepared arguments, and pending interactions needed
    /// for idempotent mid-turn recovery. Hosts must protect it accordingly.
    pub fn checkpoint_store(mut self, store: Arc<dyn CheckpointStore>) -> Self {
        self.checkpoint_store = Some(store);
        self
    }

    /// Sets the secret store.
    pub fn secret_store(mut self, store: Arc<dyn SecretStore>) -> Self {
        self.secret_store = Some(store);
        self
    }

    /// Adds an event observer.
    pub fn observer(mut self, observer: Arc<dyn EventObserver>) -> Self {
        self.observers.push(observer);
        self
    }

    /// Overrides the clock (e.g. a deterministic test clock).
    pub fn clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Sets host-supplied system instructions (neutral: no product prompt).
    pub fn system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.config.system_prompt = Some(prompt.into());
        self
    }

    /// Sets the maximum tool-execution steps in a turn. Unset, the turn is
    /// unbounded and ends when the model stops calling tools or another
    /// limit trips.
    pub fn max_tool_steps(mut self, steps: u32) -> Self {
        self.config.max_tool_steps = Some(steps);
        self
    }

    /// Sets the provider retry policy.
    pub fn retry(mut self, retry: RetryPolicy) -> Self {
        self.config.retry = retry;
        self
    }

    /// Sets an optional wall-clock turn time limit.
    pub fn turn_time_limit_ms(mut self, ms: u64) -> Self {
        self.config.turn_time_limit_ms = Some(ms);
        self
    }

    /// Sets the model-facing tool output limit (characters).
    pub fn output_limit(mut self, limit: usize) -> Self {
        self.config.output_limit = limit;
        self
    }

    /// Sets the reasoning configuration.
    pub fn reasoning(mut self, reasoning: ReasoningConfig) -> Self {
        self.config.reasoning = Some(reasoning);
        self
    }

    /// Sets the structured-output configuration.
    pub fn structured_output(mut self, structured_output: StructuredOutputConfig) -> Self {
        self.config.structured_output = Some(structured_output);
        self
    }

    /// Opts into emitting tool-call arguments verbatim on
    /// [`agent_runtime_core::event::RuntimeEvent::ToolCallRequested`]. Off by
    /// default: arguments may echo secrets or host-configured values, so only
    /// argument key names and a content fingerprint are emitted otherwise.
    pub fn emit_raw_tool_arguments(mut self, emit: bool) -> Self {
        self.config.emit_raw_tool_arguments = emit;
        self
    }

    /// Sets the tool-write conflict policy.
    pub fn conflict_policy(mut self, policy: ConflictPolicy) -> Self {
        self.config.conflict_policy = policy;
        self
    }

    /// Sets the capability downgrade policy.
    pub fn downgrade_policy(mut self, policy: DowngradePolicy) -> Self {
        self.config.downgrade = policy;
        self
    }

    /// Replaces the entire loop configuration.
    pub fn loop_config(mut self, config: LoopConfig) -> Self {
        self.config = config;
        self
    }

    /// Sets the event broadcast buffer capacity.
    pub fn event_buffer(mut self, buffer: usize) -> Self {
        self.event_buffer = buffer;
        self
    }

    /// Sets the presentation-delta coalescing byte threshold (see
    /// [`LoopConfig::delta_coalesce_bytes`]).
    pub fn delta_coalesce_bytes(mut self, bytes: usize) -> Self {
        self.config.delta_coalesce_bytes = bytes;
        self
    }

    /// Sets the presentation-delta coalescing time window in milliseconds
    /// (see [`LoopConfig::delta_coalesce_window_ms`]).
    pub fn delta_coalesce_window_ms(mut self, ms: u64) -> Self {
        self.config.delta_coalesce_window_ms = ms;
        self
    }

    /// Sets the bounded-shutdown timeout.
    pub fn shutdown_timeout_ms(mut self, ms: u64) -> Self {
        self.shutdown_timeout_ms = ms;
        self
    }

    /// Sets the bound on coalescable safe-boundary injected content queued
    /// per session (see [`SessionHandle::inject`](crate::runtime::SessionHandle::inject)).
    /// Must-deliver content is never bounded away. Defaults to 64.
    pub fn injection_queue_limit(mut self, limit: usize) -> Self {
        self.injection_queue_limit = limit;
        self
    }

    /// Sets the host bridge for bounded task-information interactions.
    pub fn interaction_broker(mut self, broker: Arc<dyn InteractionBroker>) -> Self {
        self.interaction_broker = broker;
        self
    }

    /// Explicitly allows delegated child sessions to present interactions.
    ///
    /// Disabled by default so a child cannot unexpectedly seize root UI.
    pub fn allow_child_interaction(mut self, allow: bool) -> Self {
        self.allow_child_interaction = allow;
        self
    }

    /// Routes child questionnaire requests back as typed delegation outcomes
    /// instead of presenting them through the root host broker.
    pub(crate) fn return_child_interactions_to_parent(&mut self) {
        self.return_child_interactions_to_parent = true;
        self.allow_child_interaction = false;
    }

    /// Names tools the host has reviewed as safe for a read-only child view.
    ///
    /// A child factory sets this when it has already applied its own
    /// read-only posture. The coordinator's read-only filter then keeps a
    /// named tool even when its permissions go beyond filesystem reads (a
    /// network fetch, a host-defined artifact read), as long as none of them
    /// writes or spawns a process. Unnamed tools keep the default filter.
    pub fn read_only_tool_names(mut self, names: impl IntoIterator<Item = String>) -> Self {
        self.read_only_tool_names = names.into_iter().collect();
        self
    }

    /// The host-reviewed names [`Self::read_only_tool_names`] recorded.
    pub(crate) fn reviewed_read_only_tool_names(&self) -> &std::collections::BTreeSet<String> {
        &self.read_only_tool_names
    }

    /// Retains only the registered tools `keep` accepts. Used by the
    /// delegation coordinator to derive a child's scoped tool view.
    pub(crate) fn scope_tools(&mut self, keep: impl Fn(&Arc<dyn Tool>) -> bool) {
        self.tools.retain(|tool| keep(tool));
        let retained = self
            .tools
            .iter()
            .map(|tool| agent_runtime_registry::RegistryId::tool(tool.spec().name))
            .collect::<std::collections::BTreeSet<_>>();
        self.tool_descriptor_overrides
            .retain(|descriptor| retained.contains(descriptor.id()));
    }

    /// Removes session/checkpoint stores for an explicitly ephemeral child.
    pub(crate) fn clear_session_store(&mut self) {
        self.session_store = None;
        self.checkpoint_store = None;
    }

    /// Builds the runtime, sealing the tool registry, sealing the composed
    /// `SecurityCheckSet`, and applying fail-closed defaults for any omitted
    /// services.
    ///
    /// When a workspace is configured, rejects a static tool write scope that
    /// it does not contain, with [`agent_runtime_core::error::ErrorKind::Config`]
    /// and [`agent_runtime_core::error::FailureClass::InvalidToolWriteScope`].
    /// With no configured workspace, only invocation enforces the default
    /// [`DenyAllWorkspace`].
    ///
    /// Fails when any registered tool declares a non-empty typed permission
    /// upper bound but the host supplied neither an `Authoritative` check via
    /// [`RuntimeBuilder::security_check`] nor
    /// [`RuntimeBuilder::legacy_approval_authority`]. There is deliberately
    /// no fallback: [`agent_runtime_core::check_set::SecurityCheckSet`] is
    /// default-deny, so a runtime with no authoritative coverage would deny
    /// every authority-bearing tool call at first use rather than at build — the
    /// same reasoning that already makes a missing model profile a build
    /// failure above, not a guessed context window.
    pub fn build(mut self) -> Result<Runtime, RuntimeError> {
        if self.first_response_timeout_ms == Some(0)
            || self
                .fallback_routes
                .iter()
                .any(|route| route.first_response_timeout_ms == Some(0))
        {
            return Err(RuntimeError::config(
                "first-response timeout must be positive",
            ));
        }
        if self
            .first_response_timeout_ms
            .into_iter()
            .chain(
                self.fallback_routes
                    .iter()
                    .filter_map(|route| route.first_response_timeout_ms),
            )
            .any(|ms| {
                tokio::time::Instant::now()
                    .checked_add(std::time::Duration::from_millis(ms))
                    .is_none()
            })
        {
            return Err(RuntimeError::config(
                "first-response timeout cannot be represented",
            ));
        }
        #[cfg(feature = "external-agent")]
        if self.external_agent.is_some() && !self.fallback_routes.is_empty() {
            return Err(RuntimeError::config(
                "external-agent turns do not support model fallback",
            ));
        }
        let mut bindings = std::collections::BTreeSet::new();
        if let Some(profile) = &self.model_profile {
            bindings.insert((profile.provider.clone(), profile.model.to_string()));
        }
        for route in &self.fallback_routes {
            if !bindings.insert((route.provider().to_owned(), route.model().to_string())) {
                return Err(RuntimeError::config("duplicate model fallback binding"));
            }
        }
        if self
            .harness
            .contains_component_id(SEMANTIC_SUMMARY_COMPONENT_ID)
        {
            if self.lcm.is_some() || self.harness.contains_component_id(LCM_COMPONENT_ID) {
                return Err(RuntimeError::config(
                    "LCM and flat semantic summary (harness.semantic_summary) cannot be configured together",
                ));
            }
            if self.soft_on_turn_boundary {
                return Err(RuntimeError::config(
                    "flat semantic summary (harness.semantic_summary) conflicts with soft_on_turn_boundary(true)",
                ));
            }
        }
        self.config.steer_limits.validate()?;
        #[cfg(feature = "external-agent")]
        {
            self.external_capabilities.validate()?;
            if self.external_agent.is_none() && !self.external_capabilities.is_empty() {
                return Err(RuntimeError::config(
                    "external capabilities require an external agent backend",
                ));
            }
            #[cfg(not(feature = "external-agent-bridge"))]
            if self.external_capabilities.runtime_tools {
                return Err(RuntimeError::config(
                    "external runtime tools require the `external-agent-bridge` feature",
                ));
            }
        }
        let provider = self
            .provider
            .ok_or_else(|| RuntimeError::config("a provider is required"))?;

        // Resolve the model profile before anything else. There is deliberately
        // no fallback: a runtime that cannot say what its model's limits are
        // cannot enforce a budget, and a guessed window is how uncounted
        // context reaches a provider.
        let profile = match (self.model_profile, &self.model_catalog) {
            (Some(profile), _) => profile,
            (None, Some(catalog)) => catalog
                .resolve(
                    self.provider_name.as_deref().unwrap_or("provider"),
                    &self.config.model,
                )
                .map_err(|err| {
                    RuntimeError::config(format!(
                        "could not resolve a model profile for `{}`: {err}",
                        self.config.model
                    ))
                })?,
            (None, None) => {
                return Err(RuntimeError::config(format!(
                    "no model profile or catalog was configured for `{}`; \
                     supply RuntimeBuilder::model_profile or ::model_catalog \
                     so context limits can be enforced before any request",
                    self.config.model
                )));
            }
        };

        if profile.model != self.config.model {
            return Err(RuntimeError::config(format!(
                "model profile `{}` does not match RuntimeBuilder target model `{}`",
                profile.model, self.config.model
            )));
        }
        if self.fallback_routes.iter().any(|route| {
            route.provider() == profile.provider.as_str() && route.model() == &profile.model
        }) {
            return Err(RuntimeError::config(
                "duplicate primary model fallback binding",
            ));
        }

        let context_policy = self.context_policy.take().unwrap_or_else(|| {
            ContextPolicy::new(
                RegistryRevision::new("default-context-policy-1"),
                self.config.max_output_tokens.unwrap_or(1_024),
                0,
            )
        });
        if let Some(policy) = self.working_set {
            policy.validate()?;
            if policy.target_tokens
                > ContextBudget::from_limits(&profile.limits, &context_policy).input_budget
            {
                return Err(RuntimeError::config(
                    "working-set target exceeds the resolved provider input budget",
                ));
            }
        }
        let sizer = self
            .sizer
            .take()
            .unwrap_or_else(|| Arc::new(CharRatioSizer::default()));
        if let Some(coordinator) = self.lcm.take() {
            let coordinator = Arc::new(
                (*coordinator)
                    .clone()
                    .with_planner_policy(sizer.clone(), self.working_set),
            );
            self.harness.history_projector(coordinator.clone());
            self.harness.turn_commit_hook(coordinator.clone());
            self.lcm = Some(coordinator);
        }
        let activation_budget = self.activation_budget.unwrap_or_else(|| {
            let mut resolved = ContextBudget::from_limits(&profile.limits, &context_policy);
            if let Some(policy) = self.working_set {
                resolved.capability_budget = resolved.capability_budget.min(policy.hard_tokens);
            }
            ActivationBudget::new(resolved.capability_budget, 8)
        });
        let harness = Arc::new(self.harness.seal()?);
        let live_abilities = if self.live_ability_routing {
            if let Some(ability) = self.abilities.iter().find(|ability| {
                ability.descriptor().kind() == &agent_runtime_ability::AbilityKind::Tool
            }) {
                return Err(RuntimeError::config(format!(
                    "tool ability `{}` must be registered through RuntimeBuilder::tool plus \
                     ::tool_ability_descriptor so delegation scoping cannot retain a descriptor \
                     without its executable implementation",
                    ability.descriptor().id()
                )));
            }
            let mut sealed = LiveAbilityRuntime::seal(
                std::mem::take(&mut self.tools),
                self.tool_descriptor_overrides,
                self.abilities,
                self.capability_resolver,
                self.activation_policy,
                self.activation_context,
                self.scope_inputs,
                activation_budget,
            )?;
            Arc::get_mut(&mut sealed.runtime)
                .expect("newly sealed runtime is exclusively owned")
                .set_pinned(self.pinned_abilities);
            self.tools = sealed.tools;
            Some(sealed.runtime)
        } else {
            if !self.tool_descriptor_overrides.is_empty() || !self.abilities.is_empty() {
                return Err(RuntimeError::internal(
                    "ability composition was registered without live routing",
                ));
            }
            None
        };

        let privileged_tools: Vec<String> = self
            .tools
            .iter()
            .map(|tool| tool.spec())
            .filter(|spec| !spec.permission_upper_bound.is_empty())
            .map(|spec| spec.name)
            .collect();

        let mut check_set_builder = SecurityCheckSetBuilder::new(
            self.enforcement_limits.unwrap_or_default(),
            self.clock.clone(),
        );
        let mut has_authoritative_check = self.has_authoritative_check;
        for (check, mode, coverage, action_class) in self.security_checks {
            check_set_builder.register(check, mode, coverage, action_class);
        }
        if self.legacy_approval_authority {
            let compat = Arc::new(LegacyApprovalAuthority::new());
            let coverage = compat.coverage().clone();
            check_set_builder.register(
                compat,
                SecurityCheckMode::Authoritative,
                coverage,
                ActionClass::new("legacy-compat"),
            );
            has_authoritative_check = true;
        }
        if !privileged_tools.is_empty() && !has_authoritative_check {
            return Err(RuntimeError::config(format!(
                "tool(s) {privileged_tools:?} declare non-empty typed permission upper bounds \
                 (including read or host-defined authority), but no authoritative \
                 SecurityCheck was registered and RuntimeBuilder::legacy_approval_authority() \
                 was not called; register an authoritative check via \
                 RuntimeBuilder::security_check(...), or opt into the shipped compatibility \
                 check by calling RuntimeBuilder::legacy_approval_authority()"
            )));
        }
        let security_check_set = Arc::new(
            check_set_builder
                .seal()
                .map_err(|err| RuntimeError::config(err.to_string()))?,
        );

        let mut registry = ToolRegistry::new();
        registry.register_all(self.tools)?;
        let registry = registry.seal();

        if let Some(workspace) = &self.workspace {
            for spec in registry.specs() {
                for scope in spec.effects.write_scopes() {
                    crate::tool::validate_write_scope(workspace.as_ref(), scope).map_err(
                        |message| {
                            RuntimeError::config(format!("tool `{}`: {message}", spec.name))
                                .with_class(FailureClass::InvalidToolWriteScope(Box::new(
                                    ToolWriteScopeViolation {
                                        tool: spec.name.clone(),
                                        scope: scope.as_str().to_owned(),
                                        workspace: workspace.root().to_owned(),
                                    },
                                )))
                        },
                    )?;
                }
            }
        }

        let approval = self
            .approval
            .unwrap_or_else(|| Arc::new(UnavailableApproval));
        let workspace = self.workspace.unwrap_or_else(|| Arc::new(DenyAllWorkspace));

        let config = Arc::new(self.config);
        let security = SecurityConfig {
            check_set: security_check_set,
            subject: self
                .security_subject
                .unwrap_or_else(|| SecuritySubject::new("runtime")),
            tenant: self.tenant.unwrap_or_else(|| TenantId::new("default")),
        };
        let executor = ToolExecutor::new(
            registry.clone(),
            approval,
            workspace,
            self.clock.clone(),
            config.output_limit,
            config.conflict_policy,
            security,
        );
        // A profile already names its provider; fall back to it so a manifest
        // never records a placeholder the host never chose.
        let provider_name = self
            .provider_name
            .unwrap_or_else(|| profile.provider.clone());
        if let Some(endpoint) = self.cache_endpoint_identity.as_ref() {
            endpoint.validate().map_err(|error| {
                RuntimeError::config(format!("invalid cache endpoint identity: {error}"))
            })?;
        }
        let requested_cache_capability = self
            .cache_capability
            .unwrap_or_else(|| {
                ProviderCacheCapability::none(
                    RegistryRevision::new("no-provider-cache-1"),
                    "unspecified",
                )
            })
            .validated_or_none();
        let cache_capability = reconcile_cache_capability(
            requested_cache_capability,
            provider_name.as_str(),
            provider.capabilities(&config.model),
        )
        .validated_or_none();
        if let Some(resource) = cache_capability.resource_identity.as_ref() {
            resource.validate().map_err(|error| {
                RuntimeError::config(format!("invalid cache resource identity: {error}"))
            })?;
        }
        let requires_cache_partition = cache_capability.contract.behavior.supports_stable_prefix();
        if requires_cache_partition && self.cache_endpoint_identity.is_none() {
            return Err(RuntimeError::config(
                "synthetic or resource cache capability requires a host-supplied cache endpoint identity",
            ));
        }
        let mut planner = RunPlanner::new(
            profile,
            provider_name,
            sizer,
            context_policy,
            self.compactor,
            cache_capability,
            self.revisions,
        )
        .with_nonempty_assistant_content(provider.requires_nonempty_assistant_content())
        .with_prior_reasoning(provider.replays_prior_reasoning())
        .with_hosted_tools(&config.hosted_tools);
        if let Some(policy) = self.working_set {
            planner = planner.with_input_cap(policy.hard_tokens);
        }
        if let Some(endpoint) = self.cache_endpoint_identity {
            planner = planner.with_cache_endpoint_identity(endpoint);
        }
        let planner = Arc::new(planner);

        let session_store = self.session_store;
        let checkpoint_store = self.checkpoint_store;
        let cache = Arc::new(CacheMechanism::new(provider.clone(), self.clock.clone()));
        let driver = Driver::new(
            provider,
            cache.clone(),
            registry,
            executor,
            self.clock.clone(),
            config.clone(),
            planner,
            session_store.clone(),
            checkpoint_store.clone(),
            self.interaction_broker,
            self.allow_child_interaction,
            self.return_child_interactions_to_parent,
            harness,
            live_abilities,
            self.manifest_window,
        )
        .with_history_lcm(self.lcm.clone())
        .with_model_fallback(self.fallback_routes, self.first_response_timeout_ms);
        #[cfg(feature = "external-agent")]
        let driver = driver.with_external_agent(
            self.external_agent,
            self.external_capabilities,
            self.external_excluded_tools,
        );

        let shared = RuntimeShared {
            driver,
            cache,
            clock: self.clock,
            session_store,
            checkpoint_store,
            secret_store: self.secret_store,
            observers: Arc::from(self.observers.into_boxed_slice()),
            event_buffer: self.event_buffer,
            shutdown_timeout_ms: self.shutdown_timeout_ms,
            injection_queue_limit: self.injection_queue_limit,
            active_sessions: Arc::new(ActiveSessionRegistry::default()),
            lcm: self.lcm,
            soft_on_turn_boundary: self.soft_on_turn_boundary,
            manifest_window: self.manifest_window,
        };
        Ok(Runtime::from_shared(Arc::new(shared)))
    }
}

/// Intersects the host's cache projection with the provider adapter's
/// model-scoped contract.  Cache planning is an optimization and must fail
/// closed when the two declarations disagree; ordinary provider execution is
/// intentionally unaffected and continues through the normal capability
/// validation path.
fn reconcile_cache_capability(
    requested: ProviderCacheCapability,
    provider_name: &str,
    actual: Option<Capabilities>,
) -> ProviderCacheCapability {
    let Some(actual) = actual else {
        return ProviderCacheCapability::none(requested.revision, requested.provider);
    };
    if requested.provider != provider_name {
        return ProviderCacheCapability::none(requested.revision, requested.provider);
    }

    let actual_contract = actual.cache_contract();
    if requested.contract.behavior != actual_contract.behavior {
        return ProviderCacheCapability::none(requested.revision, requested.provider);
    }

    let mut contract = requested.contract.clone();
    // Placement describes the adapter's wire rendering, which only the
    // provider knows; a host declaration cannot change it.
    contract.trailing_system = actual_contract.trailing_system;
    let exact_provider_metadata = requested.contract.retention == actual_contract.retention
        && requested.contract.key_revision == actual_contract.key_revision;
    if !exact_provider_metadata {
        // A host declaration that omits or changes provider retention/key
        // metadata cannot authorize synthetic maintenance. Keep ordinary
        // prefix evidence only; the provider contract remains the authority
        // for any future exact declaration.
        contract.retention = Default::default();
        contract.key_revision = None;
        contract.maintenance.clear();
        contract.resource_operations.clear();
        contract.conformance = None;
    }
    contract.evidence.stream &= actual_contract.evidence.stream;
    contract.evidence.resource_operations &= actual_contract.evidence.resource_operations;
    contract.evidence.cache_scoped_errors &= actual_contract.evidence.cache_scoped_errors;
    contract.maintenance = contract
        .maintenance
        .intersection(&actual_contract.maintenance)
        .copied()
        .collect();
    contract.resource_operations = contract
        .resource_operations
        .intersection(&actual_contract.resource_operations)
        .copied()
        .collect();
    // Maintenance streams and resource actions are only useful when their
    // corresponding evidence channel is present. Keep the ordinary provider
    // capability intact, but make cache projection fail closed instead of
    // authorizing an operation whose result Runtime cannot observe.
    if !contract.evidence.stream {
        contract.maintenance.clear();
        contract.conformance = None;
    }
    if !contract.evidence.resource_operations {
        contract.resource_operations.clear();
    }
    if contract.conformance != actual_contract.conformance {
        contract.conformance = None;
    }
    let resource_identity = if matches!(
        actual_contract.behavior,
        agent_runtime_core::provider::ProviderCacheBehavior::ExplicitResource
    ) && !contract.resource_operations.is_empty()
    {
        requested.resource_identity
    } else {
        None
    };

    ProviderCacheCapability {
        revision: requested.revision,
        provider: requested.provider,
        supports_stable: requested.supports_stable
            && actual_contract.behavior.supports_stable_prefix(),
        supports_ephemeral: requested.supports_ephemeral
            && matches!(
                actual_contract.behavior,
                ProviderCacheBehavior::ExplicitBreakpoint { .. }
            ),
        contract,
        resource_identity,
    }
}

#[cfg(test)]
mod tests {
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
            .with_image_window(agent_runtime_context::ImageWindow { inline: 10 });
        let builder = RuntimeBuilder::new(ModelId::new("fake")).context_policy(policy);
        assert_eq!(
            builder.context_policy.unwrap().image_window,
            Some(agent_runtime_context::ImageWindow { inline: 10 })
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
        let requested =
            ProviderCacheCapability::full(RegistryRevision::new("host-cache-1"), "fake");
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
        assert!(!reconciled.contract.supports_synthetic(
            agent_runtime_core::provider::ProviderAttemptPurpose::CacheKeepalive
        ));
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
}

#[cfg(test)]
mod semantic_summary_tests {
    use super::*;
    use crate::harness::{
        ComponentDescriptor, LcmCoordinatorPolicy, LcmTimelineBinding, SemanticSummaryPolicy,
        StaticLcmTimelineResolver, SummaryModel, SummaryModelRequest, SummaryModelResponse,
        TurnCommitPatch, TurnCommitView,
    };
    use agent_runtime_core::artifact::{
        ArtifactChunk, ArtifactError, ArtifactRead, ArtifactRef, ArtifactStore, ArtifactWrite,
    };
    use agent_runtime_core::catalog::ModelLimits;
    use agent_runtime_core::error::ErrorKind;
    use agent_runtime_core::ids::SessionId;
    use agent_runtime_lcm::memory::InMemoryLcmStore;
    use agent_runtime_lcm::{
        LcmSummaryError, LcmSummaryModel, LcmSummaryModelRequest, LcmSummaryModelResponse,
        LcmTimelineId,
    };
    use agent_runtime_provider::fake::FakeProvider;
    use async_trait::async_trait;

    #[derive(Debug)]
    struct UnusedArtifacts;

    #[async_trait]
    impl ArtifactStore for UnusedArtifacts {
        async fn put(&self, _write: ArtifactWrite) -> Result<ArtifactRef, ArtifactError> {
            panic!("build must not write artifacts")
        }

        async fn read(&self, _read: ArtifactRead) -> Result<ArtifactChunk, ArtifactError> {
            panic!("build must not read artifacts")
        }
    }

    #[derive(Debug)]
    struct UnusedSummaryModel {
        revision: RegistryRevision,
    }

    #[async_trait]
    impl SummaryModel for UnusedSummaryModel {
        fn id(&self) -> &str {
            "summary-model"
        }
        fn revision(&self) -> RegistryRevision {
            self.revision.clone()
        }
        async fn summarize(
            &self,
            _request: &SummaryModelRequest,
        ) -> Result<SummaryModelResponse, RuntimeError> {
            panic!("build must not summarize")
        }
    }

    #[async_trait]
    impl LcmSummaryModel for UnusedSummaryModel {
        fn id(&self) -> &str {
            "summary-model"
        }
        fn revision(&self) -> &RegistryRevision {
            &self.revision
        }
        async fn summarize(
            &self,
            _request: &LcmSummaryModelRequest,
        ) -> Result<LcmSummaryModelResponse, LcmSummaryError> {
            panic!("build must not summarize")
        }
    }

    fn summary() -> Arc<SemanticSummaryCoordinator> {
        Arc::new(
            SemanticSummaryCoordinator::new(
                Arc::new(UnusedArtifacts),
                Arc::new(UnusedSummaryModel {
                    revision: RegistryRevision::new("model-v1"),
                }),
                SemanticSummaryPolicy {
                    input_budget_tokens: 100_000,
                    ..SemanticSummaryPolicy::new(RegistryRevision::new("policy-v1"))
                },
            )
            .unwrap(),
        )
    }

    fn lcm() -> Arc<LcmCoordinator> {
        let timeline = LcmTimelineId::new("composition-test");
        let store = Arc::new(InMemoryLcmStore::new(timeline.clone()));
        let binding = LcmTimelineBinding::new(
            SessionId::new("composition-test"),
            timeline,
            RegistryRevision::new("binding-v1"),
            store.authority(),
        )
        .unwrap();
        Arc::new(
            LcmCoordinator::new(
                store,
                Arc::new(UnusedSummaryModel {
                    revision: RegistryRevision::new("model-v1"),
                }),
                Arc::new(StaticLcmTimelineResolver::new(binding)),
                LcmCoordinatorPolicy {
                    input_budget_tokens: 100_000,
                    ..Default::default()
                },
            )
            .unwrap(),
        )
    }

    fn builder() -> RuntimeBuilder {
        RuntimeBuilder::new(ModelId::new("fake"))
            .model_profile(ResolvedModelProfile::explicit(
                "fake",
                ModelId::new("fake"),
                ModelLimits::new(128_000, 128_000, 4_096),
            ))
            .provider(Arc::new(FakeProvider::text_reply("ok")))
    }

    fn assert_lcm_conflict(builder: RuntimeBuilder) {
        let error = builder.build().unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(error.message.contains("LCM"), "{error}");
        assert!(
            error.message.contains("harness.semantic_summary"),
            "{error}"
        );
    }

    #[test]
    fn semantic_summary_method_conflicts_with_lcm_in_either_order() {
        assert_lcm_conflict(builder().lcm(lcm()).semantic_summary(summary()));
        assert_lcm_conflict(builder().semantic_summary(summary()).lcm(lcm()));
    }

    #[test]
    fn semantic_summary_generic_projector_conflicts_with_lcm() {
        assert_lcm_conflict(builder().lcm(lcm()).history_projector(summary()));
    }

    #[derive(Debug)]
    struct ComponentWithSummaryId;

    #[async_trait]
    impl TurnCommitHook for ComponentWithSummaryId {
        fn descriptor(&self) -> ComponentDescriptor {
            ComponentDescriptor::new(SEMANTIC_SUMMARY_COMPONENT_ID, RegistryRevision::new("v1"))
        }
        async fn after_commit(
            &self,
            _view: &TurnCommitView,
        ) -> Result<TurnCommitPatch, RuntimeError> {
            panic!("build must not commit turns")
        }
    }

    #[test]
    fn semantic_summary_generic_hook_identity_conflicts_with_lcm() {
        assert_lcm_conflict(
            builder()
                .lcm(lcm())
                .turn_commit_hook(Arc::new(ComponentWithSummaryId)),
        );
    }

    #[test]
    fn semantic_summary_conflicts_with_soft_turn_boundary() {
        let error = builder()
            .semantic_summary(summary())
            .soft_on_turn_boundary(true)
            .build()
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(
            error.message.contains("harness.semantic_summary"),
            "{error}"
        );
        assert!(
            error.message.contains("soft_on_turn_boundary(true)"),
            "{error}"
        );
    }

    #[test]
    fn semantic_summary_generic_hook_conflicts_with_soft_turn_boundary() {
        let error = builder()
            .turn_commit_hook(Arc::new(ComponentWithSummaryId))
            .soft_on_turn_boundary(true)
            .build()
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(
            error.message.contains("soft_on_turn_boundary(true)"),
            "{error}"
        );
    }

    #[test]
    fn semantic_summary_alone_builds() {
        builder().semantic_summary(summary()).build().unwrap();
    }
}
