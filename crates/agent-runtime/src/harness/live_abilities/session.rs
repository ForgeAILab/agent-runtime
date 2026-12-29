use super::*;

/// The epoch rendered in the provider prefix, not the (possibly newer)
/// execution epoch. Persist only its index: restore reauthorizes the payloads.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct AbilityPrefix {
    profile: Fingerprint,
    history_offset: usize,
    interaction_ready: bool,
    pub(super) epoch: usize,
}

#[derive(Serialize, Deserialize)]
pub(super) struct PersistedActivationState {
    pub(super) snapshot: String,
    pub(super) view: String,
    pub(super) initialized: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) prefix: Option<AbilityPrefix>,
    pub(super) epochs: Vec<Vec<(RegistryId, RegistryRevision)>>,
    pub(super) pending: Vec<(RegistryId, RegistryRevision)>,
    pub(super) staged: Vec<(ToolCallId, Vec<(RegistryId, RegistryRevision)>)>,
}

#[derive(Clone)]
pub(super) enum RebasePlacement {
    Active,
    Pending,
    Staged(ToolCallId),
}

#[derive(Clone)]
pub(super) struct RebaseCandidate {
    pub(super) revision: RegistryRevision,
    pub(super) placement: RebasePlacement,
}

/// Session-owned scoped view and activation history.
pub(crate) struct SessionAbilities {
    /// True only when validated persisted state was rebased during startup.
    pub(crate) rebased: bool,
    pub(super) snapshot: Fingerprint,
    pub(super) scoped: ScopedRegistry,
    pub(super) descriptor_view: RegistryView<AbilityDescriptor>,
    pub(super) descriptors: RegistrySnapshot<AbilityDescriptor>,
    pub(super) routing_hints: Vec<String>,
    pub(super) state: Arc<Mutex<SessionActivationState>>,
}

impl fmt::Debug for SessionAbilities {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state.lock().expect("activation state poisoned");
        formatter
            .debug_struct("SessionAbilities")
            .field("view", &self.scoped.fingerprint())
            .field("visible", &self.descriptor_view.len())
            .field("epochs", &state.epochs.history().len())
            .field("pending", &state.pending.len())
            .finish_non_exhaustive()
    }
}

pub(super) struct SessionActivationState {
    pub(super) prefix: Option<AbilityPrefix>,
    pub(super) epochs: ActivationEpochs,
    pub(super) materialized: BTreeMap<RegistryId, Activated>,
    pub(super) initialized: bool,
    pub(super) pending: BTreeMap<RegistryId, (RegistryRevision, Activated)>,
    pub(super) staged: BTreeMap<ToolCallId, BTreeMap<RegistryId, (RegistryRevision, Activated)>>,
}

impl SessionAbilities {
    pub(super) fn active_ids(&self) -> Vec<RegistryId> {
        self.state
            .lock()
            .expect("activation state poisoned")
            .epochs
            .current()
            .map(|epoch| epoch.activated().iter().map(|(id, _)| id.clone()).collect())
            .unwrap_or_default()
    }

    pub(crate) fn capability_catalog(&self) -> Vec<crate::capability::CapabilityCatalogEntry> {
        let active = self.active_ids();
        self.descriptors
            .iter()
            .map(|entry| crate::capability::CapabilityCatalogEntry {
                id: entry.id().clone(),
                summary: entry.card().summary.clone(),
                kind: entry.payload().kind().clone(),
                state: if self.descriptor_view.get(entry.id()).is_none() {
                    crate::capability::CapabilityState::Denied
                } else if active.contains(entry.id()) {
                    crate::capability::CapabilityState::Active
                } else {
                    crate::capability::CapabilityState::Available
                },
            })
            .collect()
    }

    pub(crate) fn has_staged_call(&self, call: &ToolCallId) -> bool {
        self.state
            .lock()
            .expect("activation state poisoned")
            .staged
            .contains_key(call)
    }

    /// An interrupted turn cannot promote its unfinished activation work.
    /// Already active capabilities remain subject to the normal scoped rebase.
    pub(crate) fn discard_uncommitted_activation(&self) {
        let mut state = self.state.lock().expect("activation state poisoned");
        state.pending.clear();
        state.staged.clear();
    }

    pub(crate) fn search_stage_guard(
        &self,
        call: &ToolCallId,
    ) -> Result<SearchStageGuard, RuntimeError> {
        let ids = self
            .state
            .lock()
            .expect("activation state poisoned")
            .staged
            .get(call)
            .ok_or_else(|| {
                RuntimeError::conflict(format!(
                    "search staging transaction `{call}` is unavailable"
                ))
            })?
            .keys()
            .cloned()
            .collect();
        Ok(SearchStageGuard {
            state: self.state.clone(),
            call: call.clone(),
            ids,
            committed: false,
            finished: false,
        })
    }

    pub(crate) fn view_fingerprint(&self) -> Fingerprint {
        self.scoped.fingerprint()
    }

    pub(crate) fn visible_count(&self) -> u32 {
        self.descriptor_view.len() as u32
    }

    pub(crate) fn current_epoch(&self) -> ActivationEpoch {
        self.state
            .lock()
            .expect("activation state poisoned")
            .epochs
            .current()
            .cloned()
            .expect("protected bootstrap creates epoch zero")
    }

    pub(crate) fn persisted_state(&self) -> VersionedSessionState {
        let state = self.state.lock().expect("activation state poisoned");
        let value = serde_json::to_value(PersistedActivationState {
            snapshot: self.snapshot.as_str().to_owned(),
            view: self.view_fingerprint().as_str().to_owned(),
            initialized: state.initialized,
            prefix: state.prefix.clone(),
            epochs: state
                .epochs
                .history()
                .iter()
                .map(|epoch| epoch.activated().to_vec())
                .collect(),
            pending: state
                .pending
                .iter()
                .map(|(id, (revision, _))| (id.clone(), revision.clone()))
                .collect(),
            staged: state
                .staged
                .iter()
                .map(|(call, entries)| {
                    (
                        call.clone(),
                        entries
                            .iter()
                            .map(|(id, (revision, _))| (id.clone(), revision.clone()))
                            .collect(),
                    )
                })
                .collect(),
        })
        .expect("runtime-owned activation state is JSON serializable");
        VersionedSessionState::new(RegistryRevision::new(ACTIVATION_STATE_REVISION), value)
            .redaction_safe()
    }

    /// Pin the first request's tools and instructions together. Older sessions
    /// have no pin: their next request starts with the entire restored epoch.
    pub(crate) fn set_prefix(
        &self,
        profile: Option<Fingerprint>,
        history_offset: usize,
        interaction_ready: bool,
    ) {
        let mut state = self.state.lock().expect("activation state poisoned");
        if state
            .prefix
            .as_ref()
            .map(|prefix| (&prefix.profile, prefix.history_offset))
            != profile.as_ref().map(|profile| (profile, history_offset))
        {
            state.prefix = profile.map(|profile| AbilityPrefix {
                profile,
                history_offset,
                interaction_ready,
                epoch: state.epochs.history().len() - 1,
            });
        }
    }

    /// A structural compaction may remove the only copy of a loaded schema.
    /// Fold once, before publishing the rebuilt plan or issuing provider I/O.
    pub(crate) fn fold_loaded(&self, interaction_ready: bool) -> bool {
        let mut state = self.state.lock().expect("activation state poisoned");
        let current = state.epochs.history().len() - 1;
        if let Some(prefix) = &mut state.prefix {
            if prefix.epoch != current {
                prefix.epoch = current;
                prefix.interaction_ready = interaction_ready;
                return true;
            }
        }
        false
    }

    pub(crate) fn in_place(&self) -> bool {
        self.state
            .lock()
            .expect("activation state poisoned")
            .prefix
            .is_some()
    }

    pub(crate) fn materialized(
        &self,
        interaction_ready: bool,
    ) -> Result<(Vec<ToolSchema>, Vec<ContextFragment>), RuntimeError> {
        let state = self.state.lock().expect("activation state poisoned");
        let epoch = match &state.prefix {
            Some(prefix) => state.epochs.history().get(prefix.epoch),
            None => state.epochs.current(),
        }
        .ok_or_else(|| RuntimeError::conflict("session has no matching activation epoch"))?;
        let mut schemas = Vec::new();
        let mut instructions = Vec::new();
        for (sequence, (id, revision)) in epoch.activated().iter().enumerate() {
            let payload = state.materialized.get(id).ok_or_else(|| {
                RuntimeError::conflict(format!(
                    "activation epoch references unavailable payload `{id}`"
                ))
            })?;
            match payload {
                Activated::ToolSchema(schema) => schemas.push(schema.clone()),
                Activated::SkillInstructions(text) => instructions.push(
                    ContextFragment::new(
                        format!("ability:{}:instructions", id.qualified()),
                        FragmentKind::AbilityInstruction,
                        FragmentSource::Ability { id: id.clone() },
                        revision.clone(),
                        FragmentContent::Text(text.clone()),
                    )
                    .with_position(ContextPosition::new(
                        agent_runtime_context::ContextLane::Capabilities,
                        sequence as u64,
                    ))
                    .with_cache_class(CacheClass::Stable),
                ),
                _ => {
                    return Err(RuntimeError::config(format!(
                        "active ability `{id}` has no direct-loop materialization"
                    )));
                }
            }
        }
        // Readiness still gates invocation. A temporary broker change must
        // not insert or remove a schema from an already sent prefix.
        if !state
            .prefix
            .as_ref()
            .map_or(interaction_ready, |prefix| prefix.interaction_ready)
        {
            schemas.retain(|schema| schema.name != crate::harness::QUESTIONNAIRE_TOOL_NAME);
        }
        if state.prefix.is_some() {
            advertise_in_place(&mut schemas);
        }
        Ok((schemas, instructions))
    }
}
