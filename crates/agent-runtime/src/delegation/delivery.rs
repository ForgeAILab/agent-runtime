//! Child outcomes committed by a serving provider turn. The protected
//! projection is the same one used for idle admission, not a second queue.

use std::sync::Weak;

use super::*;
use crate::runtime::state::SessionExecutionContext;

pub(crate) const TURN_DELIVERY_NAMESPACE: &str = "agent-runtime.delegation.turn-delivery";
const TURN_DELIVERY_REVISION: &str = "turn-delivery-1";

/// Protected transition metadata only. Resume may run before the host has
/// even received the handle with which to construct its coordinator.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct TurnDelivery {
    pub(crate) inline_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) acknowledgements: Vec<ChildOutcomeKey>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) delivered: Vec<ChildId>,
}

impl TurnDelivery {
    pub(crate) fn checkpoint(&self) -> Result<Option<VersionedSessionState>, RuntimeError> {
        if self.inline_bytes.is_none()
            && self.acknowledgements.is_empty()
            && self.delivered.is_empty()
        {
            return Ok(None);
        }
        Ok(Some(VersionedSessionState::new(
            RegistryRevision::new(TURN_DELIVERY_REVISION),
            serde_json::to_value(self)?,
        )))
    }

    pub(crate) fn restore(state: Option<&VersionedSessionState>) -> Result<Self, RuntimeError> {
        let Some(state) = state else {
            return Ok(Self::default());
        };
        let delivery: Self = serde_json::from_value(state.value.clone())?;
        if state.revision != RegistryRevision::new(TURN_DELIVERY_REVISION)
            || delivery
                .inline_bytes
                .is_some_and(|bytes| !(1..=MAX_CHILD_DELIVERY_INLINE_BYTES).contains(&bytes))
        {
            return Err(RuntimeError::conflict("invalid child delivery checkpoint"));
        }
        Ok(delivery)
    }
}

/// Lives on the session so catalog writes serialize with a recovered turn
/// even when the coordinator is attached during a checkpoint save.
#[derive(Debug, Default)]
pub(crate) struct ChildDelivery {
    pub(super) coordinator: Mutex<Weak<CoordinatorInner>>,
    pub(crate) catalog_save_gate: tokio::sync::Mutex<()>,
}

impl ChildDelivery {
    fn coordinator(&self) -> Option<DelegationCoordinator> {
        self.coordinator
            .lock()
            .expect("child delivery binding poisoned")
            .upgrade()
            .map(|inner| DelegationCoordinator { inner })
    }

    pub(crate) fn inline_bytes(&self) -> Option<usize> {
        let coordinator = self.coordinator()?;
        let config = &coordinator.inner.config;
        config
            .deliver_during_turn
            .then_some(config.delivery_inline_bytes)
    }

    /// Called under `catalog_save_gate`. A collector still staging an outcome
    /// has not crossed its save barrier and cannot enter this batch.
    pub(crate) fn ready_message(
        &self,
        execution: &SessionExecutionContext,
        parent: &SessionId,
        step: u32,
        budget: usize,
    ) -> Result<Option<(Message, Vec<ChildOutcomeKey>)>, RuntimeError> {
        let outcomes = if let Some(coordinator) = self.coordinator() {
            coordinator.take_ready_task_outcomes()
        } else {
            let extensions = execution
                .extension_state
                .lock()
                .expect("session extension state poisoned");
            let Some(state) = extensions.get(CHILD_OUTCOME_CURSOR_NAMESPACE) else {
                return Ok(None);
            };
            let catalog = extensions
                .get(CHILD_CATALOG_NAMESPACE)
                .filter(|catalog| catalog.revision == DurableChildCatalog::revision())
                .ok_or_else(|| RuntimeError::conflict("missing child catalog for turn delivery"))?;
            let catalog: DurableChildCatalog = serde_json::from_value(catalog.value.clone())?;
            if catalog.schema_version != CHILD_CATALOG_SCHEMA_VERSION
                || catalog
                    .children
                    .iter()
                    .any(|record| &record.parent_session != parent)
            {
                return Err(RuntimeError::conflict(
                    "invalid child catalog for turn delivery",
                ));
            }
            coordinator::restore_outcomes(
                parent,
                Some(state.clone()),
                catalog.children.iter().map(|entry| &entry.child).collect(),
            )?
            .ready
            .into_values()
            .collect()
        };
        if outcomes.is_empty() {
            return Ok(None);
        }
        let batch: Vec<_> = outcomes
            .into_iter()
            .map(|value| {
                (
                    ChildOutcomeKey::new(value.child().clone(), value.identity()),
                    value,
                )
            })
            .collect();
        let input = coordinator::child_completion_input(&batch, budget, format!("step-{step}"))?;
        let message = Message::system(serde_json::to_string(&input)?);
        Ok(Some((
            message,
            batch.into_iter().map(|(key, _)| key).collect(),
        )))
    }
}

/// Stage against the *saved* projection, not the live ledger: a newer child
/// can be between terminal reduction and its own catalog persistence barrier.
/// The cursor is reserved for idle admissions and does not advance here.
pub(crate) fn withdrawn_state(
    state: Option<&VersionedSessionState>,
    keys: &[ChildOutcomeKey],
) -> Result<Option<Arc<VersionedSessionState>>, RuntimeError> {
    let Some(state) = state else { return Ok(None) }; // ephemeral coordinator
    let mut protected: ProtectedChildOutcomeState = serde_json::from_value(state.value.clone())?;
    let mut ready = protected.ready.take().unwrap_or_else(|| {
        protected
            .outcomes
            .iter()
            .filter(|(key, _)| !protected.cursor.contains(key))
            .map(|(key, _)| key.clone())
            .collect()
    });
    ready.retain(|key| !keys.contains(key));
    protected.ready = Some(ready);
    protected.revision = protected
        .revision
        .max(protected.cursor.revision())
        .saturating_add(1);
    Ok(Some(Arc::new(VersionedSessionState::new(
        state.revision.clone(),
        serde_json::to_value(protected)?,
    ))))
}

impl ChildDelivery {
    /// Publish only after a successful transition. A coordinator concurrently
    /// being constructed either restores this projection or participates here.
    pub(crate) fn publish(
        &self,
        execution: &SessionExecutionContext,
        state: Option<Arc<VersionedSessionState>>,
        keys: &[ChildOutcomeKey],
    ) -> Option<DelegationCoordinator> {
        let binding = self
            .coordinator
            .lock()
            .expect("child delivery binding poisoned");
        if let Some(state) = state {
            execution
                .extension_state
                .lock()
                .expect("session extension state poisoned")
                .insert_shared(CHILD_OUTCOME_CURSOR_NAMESPACE.to_owned(), state);
        }
        let coordinator = DelegationCoordinator {
            inner: binding.upgrade()?,
        };
        coordinator.withdraw_delivered_outcomes(keys);
        Some(coordinator)
    }
}
