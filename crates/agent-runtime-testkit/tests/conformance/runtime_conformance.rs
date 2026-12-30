//! End-to-end runtime conformance against the spec scenarios.

include!("runtime_conformance/support.rs");

#[path = "runtime_conformance/capability_discovery.rs"]
mod capability_discovery;
#[path = "runtime_conformance/interaction.rs"]
mod interaction;
#[path = "runtime_conformance/local_action.rs"]
mod local_action;
#[path = "runtime_conformance/provider_loop.rs"]
mod provider_loop;

#[path = "runtime_conformance/malformed_tool_arguments.rs"]
mod malformed_tool_arguments;
#[path = "runtime_conformance/recovery.rs"]
mod recovery;
#[path = "runtime_conformance/session.rs"]
mod session;

#[path = "runtime_conformance/semantic_summary.rs"]
mod semantic_summary;

#[path = "runtime_conformance/summary_steps.rs"]
mod summary_steps;
