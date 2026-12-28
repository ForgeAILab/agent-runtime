use super::*;
use crate::runtime::{SteerReceipt, SteerRejection, SteerRejectionReason};

/// Why the coordinator could not steer a child. Session admission failures
/// retain the same reasons and bounds as [`SessionHandle::steer_current_turn`].
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum ChildSteerRejectionReason {
    /// Delegation depth, security checks or approval refused the operation.
    #[error("child steering denied: {0}")]
    Denied(Box<RuntimeError>),
    /// No such child belongs to this parent.
    #[error("unknown child")]
    UnknownChild,
    /// The child was stopped.
    #[error("child stopped")]
    Stopped,
    /// Interrupted work requires explicit resume, not steering.
    #[error("child interrupted")]
    Interrupted,
    /// The child failed terminally.
    #[error("child failed")]
    Failed,
    /// The child's lifetime expired.
    #[error("child expired")]
    Expired,
    /// The retained child cannot run under the current policy.
    #[error("incompatible child")]
    Incompatible,
    /// External agents do not consume the provider loop's steer mailbox.
    #[error("child turn is served by an external agent")]
    ExternalAgent,
    /// Another execution replaced the target during authorization.
    #[error("child turn changed during authorization")]
    TurnChanged,
    /// The child has no active turn or the session refused admission.
    #[error("child turn refused steering: {0:?}")]
    Turn(SteerRejectionReason),
}

/// Owned refusal. The input is never printed or queued as a follow-up.
#[derive(Clone, PartialEq, thiserror::Error)]
#[error("{reason}")]
pub struct ChildSteerRejection {
    /// The delegation or session admission failure.
    pub reason: ChildSteerRejectionReason,
    /// The original, unmodified input.
    pub input: UserInput,
}

impl ChildSteerRejection {
    /// Recover the input for an explicit host fallback.
    pub fn into_input(self) -> UserInput {
        self.input
    }
}

impl fmt::Debug for ChildSteerRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChildSteerRejection")
            .field("reason", &self.reason)
            .field("input", &"[redacted]")
            .finish()
    }
}

impl From<SteerRejection> for ChildSteerRejection {
    fn from(rejection: SteerRejection) -> Self {
        Self {
            reason: ChildSteerRejectionReason::Turn(rejection.reason),
            input: rejection.input,
        }
    }
}

impl DelegationCoordinator {
    /// Authorizes `delegation.steer` and targets the child's running task only.
    /// Acceptance is process-local until the child commits the steer at a safe
    /// boundary. This never starts, resumes or queues a turn; on refusal the
    /// host can recover the input and decide whether to use [`Self::follow_up`].
    pub async fn steer(
        &self,
        child: &ChildId,
        input: UserInput,
    ) -> Result<SteerReceipt, ChildSteerRejection> {
        use ChildSteerRejectionReason as Reason;

        if let Err(error) = self.check_depth() {
            return Err(ChildSteerRejection {
                reason: Reason::Denied(Box::new(error)),
                input,
            });
        }
        // Snapshot only coordinator metadata. Do not consult the child session
        // or disclose even a missing child until the parent authorizes access.
        let expected = {
            let children = self
                .inner
                .children
                .lock()
                .expect("delegation children poisoned");
            steer_target(children.get(child)).map(|(_, turn)| turn.clone())
        };
        if let Err(error) = self
            .authorize(
                "delegation.steer",
                serde_json::json!({
                    "child_id": child.as_str(),
                    "task": clip_text(&joined_input_text(&input)),
                }),
            )
            .await
        {
            return Err(ChildSteerRejection {
                reason: Reason::Denied(Box::new(error)),
                input,
            });
        }

        // Stop and binding changes take this same lock. Keep it through the
        // synchronous session admission, which fences shutdown and turn close.
        let children = self
            .inner
            .children
            .lock()
            .expect("delegation children poisoned");
        let target = expected.and_then(|expected| {
            let (handle, current) = steer_target(children.get(child))?;
            if !Arc::ptr_eq(&expected, current) {
                return Err(Reason::TurnChanged);
            }
            if self.inner.parent.inner().cancel.is_cancelled() {
                return Err(Reason::Turn(SteerRejectionReason::Shutdown));
            }
            #[cfg(feature = "external-agent")]
            if handle.inner().shared.driver.uses_external_agent() {
                return Err(Reason::ExternalAgent);
            }
            Ok((handle, current))
        });
        match target {
            Ok((handle, turn)) => handle
                .steer_current_turn(Some(turn), input)
                .map_err(Into::into),
            Err(reason) => Err(ChildSteerRejection { reason, input }),
        }
    }
}

fn steer_target(
    entry: Option<&ChildEntry>,
) -> Result<(&SessionHandle, &Arc<TurnId>), ChildSteerRejectionReason> {
    use ChildSteerRejectionReason as Reason;
    let entry = entry.ok_or(Reason::UnknownChild)?;
    let status = entry.status.borrow();
    let inactive = Reason::Turn(SteerRejectionReason::NoActiveTurn);
    match status.state {
        ChildState::Idle => Err(inactive),
        ChildState::Stopped { .. } => Err(Reason::Stopped),
        ChildState::Interrupted { .. } => Err(Reason::Interrupted),
        ChildState::Failed => Err(Reason::Failed),
        ChildState::Expired => Err(Reason::Expired),
        ChildState::Running if status.incompatibility.is_some() => Err(Reason::Incompatible),
        ChildState::Running => match &entry.binding {
            ChildBinding::Live {
                handle,
                turn: Some(turn),
                ..
            } => Ok((handle, turn)),
            _ => Err(inactive),
        },
    }
}
