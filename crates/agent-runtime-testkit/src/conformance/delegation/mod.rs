//! Delegation conformance: lifecycle ordering, depth rejection, capacity
//! behavior, scoped child views, and cancellation propagation.
//!
//! The harness composes a parent runtime (with authoritative coverage for the
//! `agent.delegate` permission unless a suite withholds it) and a scripted
//! child factory, then asserts the `agent-delegation` capability contract.

include!("support.rs");

mod authorization;
mod durable_recovery;
#[cfg(test)]
mod during_turn;
mod history;
mod lifecycle;
mod limit_outcome;
mod returned_input;
mod tool_delivery;

pub use authorization::*;
pub use durable_recovery::*;
pub use history::*;
pub use lifecycle::*;
pub use limit_outcome::*;
pub use returned_input::*;
pub use tool_delivery::*;
