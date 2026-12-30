//! Reusable, opinionated harness components above the neutral turn kernel.

mod artifacts;
mod capability_search;
mod fetch;
mod goals;
#[cfg(feature = "lcm")]
mod lcm;
#[cfg(feature = "lcm")]
mod legacy_semantic_summary;
mod live_abilities;
mod memory;
mod pipeline;
mod questionnaire;
mod semantic_summary;
mod semantic_summary_state;
mod todos;

#[cfg(feature = "provider-summary")]
pub use agent_runtime_lcm::{ProviderLcmSummaryModel, ProviderSummaryLimits, ProviderSummaryScope};

#[cfg(feature = "lcm")]
pub use agent_runtime_lcm::{
    ExpansionItem, ExpansionRequest, LcmExpansion, LcmExpansionCursor, LcmNodeId, LcmReader,
    LcmStore, LcmSummaryModel, LcmSummaryModelRequest, LcmSummaryModelResponse, LcmView,
    LcmViewAuthority, LcmWriter,
};
pub use artifacts::{
    ARTIFACT_READ_PERMISSION, ARTIFACT_READ_TOOL_NAME, ArtifactOffloader, ArtifactReadTool,
    DEFAULT_ARTIFACT_OFFLOAD_THRESHOLD, DEFAULT_ARTIFACT_PREVIEW_CHARS,
    DEFAULT_ARTIFACT_READ_BYTES,
};
pub use capability_search::{
    CAPABILITY_ACTIVATE_TOOL_NAME, CAPABILITY_SEARCH_TOOL_NAME, CapabilityActivateTool,
    CapabilitySearchTool, MAX_CAPABILITY_SEARCH_RESULTS,
};
pub use fetch::{
    DEFAULT_MAX_FETCH_BYTES, DEFAULT_MAX_OUTPUT_CHARS, FETCH_TOOL_NAME, FetchFormat, FetchRequest,
    FetchResponse, FetchSecurityPolicy, FetchTool, FetchTransport, ValidatedUrl,
    format_untrusted_prefix, html_to_markdown, html_to_text,
};
pub use goals::{
    CREATE_GOAL_TOOL_NAME, CreateGoalTool, GET_GOAL_TOOL_NAME, GetGoalTool, GoalComponent,
    UPDATE_GOAL_TOOL_NAME, UpdateGoalTool,
};
#[cfg(feature = "lcm")]
pub use lcm::{
    DEFAULT_FORK_SUMMARY_MAX_CHARS, DefaultLcmSourceClassifier, LCM_IDLE_COMPACTION_PURPOSE,
    LCM_STATE_SCHEMA_VERSION, LCM_SUMMARY_PURPOSE, LcmCoordinator, LcmCoordinatorPolicy,
    LcmSourceClassifier, LcmTimelineBinding, LcmTimelineResolver, StaticLcmTimelineResolver,
};
#[cfg(feature = "lcm")]
#[allow(unused_imports)]
pub(crate) use lcm::{EphemeralLcmGuard, LcmExpansionObservation, import_semantic_summary_v1};

/// Stable state namespace, also recognized when the coordinator is not built.
pub const LCM_COMPONENT_ID: &str = "harness.lcm";

/// Explicit host recovery choice; absence fails closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LcmRecoveryPolicy {
    /// Retain canonical source identity and project the existing summaries.
    Adopt,
    /// Replace the timeline and carry its projected summary.
    Fork,
    /// Logically retire the old binding and start an empty replacement.
    Retire,
}

pub(crate) use live_abilities::{
    ACTIVATION_STATE_NAMESPACE, LiveAbilityRuntime, SessionAbilities, emit_activation_epoch,
};
pub use memory::{
    MAX_MEMORY_ID_CHARS, MAX_MEMORY_RECORD_CHARS, MAX_MEMORY_RECORDS, MAX_MEMORY_TOTAL_CHARS,
    MemoryContributor, MemoryQuery, MemoryRecord, MemorySource,
};
pub use pipeline::{
    BeforeProviderPatch, ComponentDescriptor, ComponentId, ComponentPhase, ContextContributor,
    ContextPatch, ContextView, HarnessEvent, HarnessPipeline, HarnessPipelineBuilder,
    HistoryProjection, HistoryProjector, HistoryView, IdleCompactionResult, ModelInterceptor,
    ModelRequestPatch, ModelView, SessionStatePatch, ToolOutputPatch, ToolOutputProcessor,
    ToolOutputView, ToolViewContext, ToolViewPatch, ToolViewResolver, TurnCommitHook,
    TurnCommitPatch, TurnCommitView,
};
pub use questionnaire::{QUESTIONNAIRE_TOOL_NAME, QuestionnaireTool};
pub use semantic_summary::{
    DEFAULT_MAX_SUMMARY_CHARS, DEFAULT_SUMMARY_TRIGGER_PERCENT, DEFAULT_SUMMARY_USER_TOKENS,
    ProtectedSemanticSummary, ProtectedSummaryBody, SEMANTIC_SUMMARY_COMPONENT_ID,
    SEMANTIC_SUMMARY_IDLE_COMPACTION_PURPOSE, SEMANTIC_SUMMARY_PURPOSE,
    SEMANTIC_SUMMARY_STATE_SCHEMA_VERSION, SemanticSummaryCoordinator, SemanticSummaryPolicy,
    SummaryAttachment, SummaryModel, SummaryModelRequest, SummaryModelResponse,
    protected_semantic_summary_from_state,
};
pub(crate) use semantic_summary::{fork_summary, protected_summary_from_patch};
pub use todos::{
    MAX_TODO_ID_CHARS, MAX_TODO_ITEMS, MAX_TODO_TEXT_CHARS, TODO_STATE_SCHEMA_VERSION,
    TODO_TURN_ENDED_UNFINISHED, TodoComponent, TodoItem, TodoState, TodoStatus,
    WRITE_TODOS_TOOL_NAME, WriteTodosTool,
};
