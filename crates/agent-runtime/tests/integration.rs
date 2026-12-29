//! Runtime integration scenarios, grouped in one harness.

#[path = "integration/active_turn_steering.rs"]
mod active_turn_steering;
#[path = "integration/cache_admission.rs"]
mod cache_admission;
#[path = "integration/cache_evidence.rs"]
mod cache_evidence;
#[path = "integration/context_observer.rs"]
mod context_observer;
#[path = "integration/context_window_resume.rs"]
mod context_window_resume;
#[path = "integration/delta_coalescing.rs"]
mod delta_coalescing;
#[path = "integration/external_agent.rs"]
mod external_agent;
#[path = "integration/failed_tool_step_pairing.rs"]
mod failed_tool_step_pairing;
#[path = "integration/fetch_tool_integration.rs"]
mod fetch_tool_integration;
#[path = "integration/interrupted_turn_admission.rs"]
mod interrupted_turn_admission;
#[path = "integration/intra_turn_compaction.rs"]
mod intra_turn_compaction;
#[path = "integration/invalid_tool_arguments.rs"]
mod invalid_tool_arguments;
#[path = "integration/late_abilities.rs"]
mod late_abilities;
#[cfg(feature = "lcm")]
#[path = "integration/lcm_expansion.rs"]
mod lcm_expansion;
#[cfg(feature = "lcm")]
#[path = "integration/lcm_failed_turn_recovery.rs"]
mod lcm_failed_turn_recovery;
#[cfg(feature = "lcm")]
#[path = "integration/lcm_legacy_resume_integration.rs"]
mod lcm_legacy_resume_integration;
#[cfg(feature = "lcm")]
#[path = "integration/lcm_unsigned_reasoning.rs"]
mod lcm_unsigned_reasoning;
#[path = "integration/local_tool_actions.rs"]
mod local_tool_actions;
#[path = "integration/offline_wait.rs"]
mod offline_wait;
#[path = "integration/parallel_tool_execution.rs"]
mod parallel_tool_execution;
#[path = "integration/reasoning_preservation.rs"]
mod reasoning_preservation;
#[path = "integration/replay_and_persistence.rs"]
mod replay_and_persistence;
#[path = "integration/safe_boundary_injection.rs"]
mod safe_boundary_injection;
#[path = "integration/sent_notes_resume.rs"]
mod sent_notes_resume;
#[path = "integration/session_journal.rs"]
mod session_journal;
#[path = "integration/session_journal_equivalence.rs"]
mod session_journal_equivalence;
#[path = "integration/session_journal_failed_acceptance.rs"]
mod session_journal_failed_acceptance;
#[path = "integration/structured_output.rs"]
mod structured_output;
#[path = "integration/tool_argument_redaction.rs"]
mod tool_argument_redaction;
