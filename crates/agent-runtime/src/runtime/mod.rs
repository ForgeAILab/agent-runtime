//! The embeddable runtime facade.
//!
//! - [`RuntimeBuilder`] — collects host services and neutral configuration.
//! - [`Runtime`] — the immutable, daemonless composition; starts sessions.
//! - [`SessionHandle`] — send input, subscribe to events, interrupt, shut down.
//! - [`TurnHandle`] — wait for or interrupt one accepted turn.

pub mod builder;
pub mod command;
pub mod emitter;
pub mod engine;
mod extensions;
mod fallback;
pub(crate) mod fork;
pub mod goal;
pub(crate) mod history;
pub mod inject;
pub(crate) mod journal;
pub(crate) mod manifests;
pub mod session;
mod snapshot;
pub mod state;
pub(crate) mod steer;
pub(crate) mod transcript;

pub use agent_runtime_core::steer::{
    SteerLimits, SteerReceipt, SteerRejection, SteerRejectionReason,
};
pub use builder::{RuntimeBuilder, WorkingSetPolicy};
pub use command::{
    COMMAND_SCHEMA_VERSION, CheckpointRecoveryPolicy, StartSession, StartSessionMode,
};
pub use emitter::{EventEmitter, RuntimeEventStream};
pub use engine::Runtime;
pub use fallback::ModelRoute;
pub use fork::{ForkLcm, ForkSeed, ForkSession};
pub use goal::{GoalAdmissionGate, GoalController, GoalControllerConfig};
pub use inject::{InjectedContent, UnresolvedInjections};
pub use manifests::MANIFEST_BOUNDARY_NAMESPACE;
#[cfg(feature = "lcm")]
pub use session::IdleCompactionAdmission;
pub use session::{
    CurrentCacheIdentityLease, InternalTurnAdmission, SemanticIdleCompactionAdmission,
    SessionHandle, TurnHandle,
};
pub use state::{SessionExecutionContext, SessionState};
