//! Reconcile ordinary and protected records before publishing a session.

use super::*;

/// Redaction-safe extension namespace that fences one idle LCM batch to the
/// usage ledger of its terminal predecessor checkpoint.
pub(crate) const IDLE_BOUNDARY_NAMESPACE: &str = "runtime.lcm.idle_boundary";

/// Combines the host-policy SessionStore view with the exact protected state
/// retained by a terminal checkpoint.
///
/// Overlay is only safe when both stores represent the same canonical terminal
/// boundary. An ordinary snapshot ahead of a stale terminal checkpoint must
/// not have its sensitive state regressed. Extension namespaces are the
/// inverse of ordinary storage: the protected checkpoint is exact and overlays
/// the ordinary view, which is allowed to omit sensitive values. A namespace
/// whose state-schema revision differs cannot be interpreted safely and fails
/// closed.
pub(crate) fn merge_terminal_checkpoint_snapshot(
    canonical: &mut SessionSnapshot,
    protected: &SessionSnapshot,
    flat_summary: bool,
) -> Result<(), RuntimeError> {
    if canonical.id != protected.id {
        return Err(RuntimeError::conflict(
            "canonical session and terminal checkpoint identities differ",
        ));
    }
    if canonical.identity.turn < protected.identity.turn
        || canonical.identity.request < protected.identity.request
        || canonical.identity.attempt < protected.identity.attempt
        || canonical.identity.tool_call < protected.identity.tool_call
        || canonical.identity.event < protected.identity.event
        || canonical.identity.event_seq < protected.identity.event_seq
    {
        return Err(RuntimeError::conflict(
            "canonical session identity and terminal checkpoint are from different boundaries",
        ));
    }
    if canonical.history.len() != protected.history.len()
        || canonical
            .history
            .iter()
            .zip(&protected.history)
            .any(|(ordinary, exact)| ordinary.role != exact.role)
    {
        return Err(RuntimeError::conflict(
            "canonical session history and terminal checkpoint are from different boundaries",
        ));
    }
    if canonical.usage != protected.usage {
        let predecessor =
            agent_runtime_registry::Fingerprint::of(serde_json::to_vec(&canonical.usage)?);
        let idle_successor = protected
            .extension_state
            .get(IDLE_BOUNDARY_NAMESPACE)
            .is_some_and(|state| {
                state.revision.as_str() == "lcm-idle-boundary-1"
                    && state.sensitivity
                        == agent_runtime_core::store::SessionStateSensitivity::RedactionSafe
                    && state.value["predecessor_usage"] == serde_json::json!(predecessor)
                    && protected
                        .usage
                        .records()
                        .starts_with(canonical.usage.records())
                    && protected.usage.records()[canonical.usage.records().len()..]
                        .iter()
                        .all(|record| {
                            matches!(
                                record.source,
                                agent_runtime_core::usage::UsageSource::SemanticSummary
                            )
                        })
            });
        if !idle_successor {
            return Err(RuntimeError::conflict(
                "canonical usage ledger and terminal checkpoint are from different boundaries",
            ));
        }
        canonical.usage = protected.usage.clone();
    }
    validate_boundary_pair(canonical, protected)?;

    for (namespace, exact) in &protected.extension_state {
        // A successful one-time LCM import may be newer than the terminal
        // checkpoint that carried the old flat-summary namespace. Once the
        // canonical snapshot contains only the replacement, do not resurrect
        // the legacy component during protected-state overlay.
        if !flat_summary
            && namespace == SEMANTIC_SUMMARY_COMPONENT_ID
            && canonical.extension_state.contains_key(LCM_COMPONENT_ID)
            && !canonical
                .extension_state
                .contains_key(SEMANTIC_SUMMARY_COMPONENT_ID)
        {
            continue;
        }
        if let Some(ordinary) = canonical.extension_state.get(namespace)
            // The flat descriptor identifies the writer, not the wire schema.
            // The selected state still goes through decode and history verification.
            && !(flat_summary && namespace == SEMANTIC_SUMMARY_COMPONENT_ID)
            && ordinary.revision != exact.revision
        {
            if namespace == LCM_COMPONENT_ID {
                let same_identity = [
                    "schema_version",
                    "timeline_id",
                    "binding_revision",
                    "store_revision",
                    "classifier_revision",
                    "content_guard_id",
                    "content_guard_revision",
                ]
                .iter()
                .all(|field| ordinary.value[field] == exact.value[field]);
                if !same_identity {
                    return Err(RuntimeError::conflict(
                        "ordinary and protected LCM identities differ",
                    ));
                }
                // The exact checkpoint remains authority. Coordinator
                // validation rebuilds tunables after overlay, even when
                // an earlier rebuild was saved only to ordinary storage.
                canonical
                    .extension_state
                    .insert(namespace.clone(), exact.clone());
                continue;
            }
            return Err(RuntimeError::conflict(format!(
                "extension state namespace `{namespace}` has incompatible revisions \
                     (session store `{}`, checkpoint `{}`)",
                ordinary.revision, exact.revision
            )));
        }
        // These runtime-owned values are immutable after creation. Ordinary
        // storage may redact their bodies even at a newer write timestamp.
        let immutable_fork_state = namespace == crate::runtime::fork::SUMMARY_SEED_NAMESPACE
            || namespace == crate::runtime::fork::PENDING_FORK_NAMESPACE;
        if immutable_fork_state
            || canonical.updated <= protected.updated
            || !canonical.extension_state.contains_key(namespace)
        {
            canonical
                .extension_state
                .insert(namespace.clone(), exact.clone());
        }
    }
    // Ordinary stores may redact registered credential literals in otherwise
    // structurally identical history. That redacted completed-turn history
    // remains canonical; the protected copy is exact authority only for
    // compatible extension namespaces omitted by ordinary storage policy.
    Ok(())
}

/// Merges only delegation-owned protected state from a newer ordinary
/// session snapshot into a non-terminal checkpoint snapshot.
///
/// A child can finish while the parent is serving an unrelated turn. The
/// child collector persists the protected catalog through `SessionStore`,
/// while the parent's non-terminal `TurnCheckpoint` cannot be rewritten by
/// that collector. On restart the checkpoint remains authoritative for the
/// canonical turn state, but the delegation namespaces must not regress to
/// the older checkpoint view. No history, usage, manifest, or identity state
/// is copied from the ordinary snapshot here.
pub(crate) fn merge_newer_nonterminal_delegation_state(
    protected: &mut SessionSnapshot,
    ordinary: &SessionSnapshot,
    flat_summary: bool,
) -> Result<(), RuntimeError> {
    if protected.id != ordinary.id {
        return Err(RuntimeError::conflict(
            "canonical session and non-terminal checkpoint identities differ",
        ));
    }

    for namespace in [CHILD_CATALOG_NAMESPACE, CHILD_OUTCOME_CURSOR_NAMESPACE] {
        let Some(state) = ordinary.extension_state.get(namespace) else {
            continue;
        };
        let replace = match protected.extension_state.get(namespace) {
            None => true,
            Some(current) => {
                if current.revision != state.revision {
                    return Err(RuntimeError::conflict(format!(
                        "delegation extension namespace `{namespace}` has incompatible revisions \
                         (checkpoint `{}`, session store `{}`)",
                        current.revision, state.revision
                    )));
                }
                match namespace {
                    CHILD_CATALOG_NAMESPACE => {
                        delegation_catalog_is_newer(&current.value, &state.value)?
                    }
                    CHILD_OUTCOME_CURSOR_NAMESPACE => {
                        protected_outcome_state_is_newer(&current.value, &state.value)?
                    }
                    _ => false,
                }
            }
        };
        if replace {
            protected
                .extension_state
                .insert(namespace.to_owned(), state.clone());
        }
    }
    merge_durable_lcm_import(protected, ordinary, flat_summary)?;
    Ok(())
}

/// Carries an already-durable one-time LCM import across an older
/// non-terminal turn checkpoint. The protected checkpoint remains authority
/// for turn progress; only this exact namespace replacement is admitted from
/// ordinary persistence.
fn merge_durable_lcm_import(
    protected: &mut SessionSnapshot,
    ordinary: &SessionSnapshot,
    flat_summary: bool,
) -> Result<(), RuntimeError> {
    let ordinary_lcm = ordinary.extension_state.get(LCM_COMPONENT_ID);
    let ordinary_legacy = ordinary.extension_state.get(SEMANTIC_SUMMARY_COMPONENT_ID);
    if ordinary_lcm.is_some() && ordinary_legacy.is_some() {
        return Err(RuntimeError::conflict(
            "canonical session contains both legacy semantic-summary and LCM state",
        ));
    }
    let protected_lcm = protected.extension_state.get(LCM_COMPONENT_ID);
    let protected_legacy = protected.extension_state.get(SEMANTIC_SUMMARY_COMPONENT_ID);
    if protected_lcm.is_some() && protected_legacy.is_some() {
        return Err(RuntimeError::conflict(
            "protected checkpoint contains both legacy semantic-summary and LCM state",
        ));
    }
    if flat_summary {
        if ordinary_lcm.is_some() || protected_lcm.is_some() {
            return Err(RuntimeError::conflict(
                "persisted LCM state requires its configured LCM coordinator",
            ));
        }
        return Ok(());
    }
    match (
        ordinary_lcm,
        ordinary_legacy,
        protected_lcm,
        protected_legacy,
    ) {
        (Some(replacement), None, None, Some(_)) => {
            protected
                .extension_state
                .remove(SEMANTIC_SUMMARY_COMPONENT_ID);
            protected
                .extension_state
                .insert(LCM_COMPONENT_ID.to_owned(), replacement.clone());
        }
        (Some(ordinary), None, Some(exact), None) if ordinary != exact => {
            return Err(RuntimeError::conflict(
                "canonical and protected LCM checkpoints differ",
            ));
        }
        _ => {}
    }
    Ok(())
}

// The same namespace checks apply before importing a journal and after
// reconciling ordinary and protected snapshots on a normal resume.
#[derive(Default)]
pub(crate) struct SummaryStrategy {
    pub(super) flat: bool,
    #[cfg(feature = "lcm")]
    pub(super) lcm: Option<Arc<LcmCoordinator>>,
}

impl SummaryStrategy {
    pub(super) fn validate(&self, snapshot: &SessionSnapshot) -> Result<(), RuntimeError> {
        let flat = snapshot
            .extension_state
            .contains_key(SEMANTIC_SUMMARY_COMPONENT_ID);
        let current = snapshot.extension_state.contains_key(LCM_COMPONENT_ID);
        if flat && current {
            return Err(RuntimeError::conflict(
                "session contains both legacy semantic-summary and LCM state",
            ));
        }
        #[cfg(feature = "lcm")]
        if self.lcm.is_some() {
            return Ok(());
        }
        if current || (flat && !self.flat) {
            return Err(RuntimeError::conflict(
                "persisted semantic-compaction state requires RuntimeBuilder::lcm (enable the `lcm` feature)",
            ));
        }
        Ok(())
    }
}

/// Validates the complete materialized evidence before a v3 pair is allowed
/// to become a native journal head.
///
/// Import is a representation change, so it must reject every record that a
/// normal resume would reject before publishing the first native boundary.
/// The later resume path still performs live LCM store/claim/DAG validation;
/// this check covers the persisted identity, configured LCM binding/frontier,
/// checkpoint operation, manifest boundary, strategy namespace and
/// ordinary/protected pair binding without provider, model or tool work.
pub(crate) fn validate_legacy_import_records(
    session: &SessionId,
    snapshot: Option<&SessionSnapshot>,
    checkpoint: Option<&TurnCheckpoint>,
    strategy: &SummaryStrategy,
) -> Result<(), RuntimeError> {
    #[cfg(feature = "test-support")]
    let _profile = agent_runtime_core::journal::profile::enter_sync("rt.runtime.import_validation");

    let validate_strategy = |snapshot: &SessionSnapshot| -> Result<(), RuntimeError> {
        strategy.validate(snapshot)?;
        #[cfg(feature = "lcm")]
        if let (Some(coordinator), Some(state)) = (
            &strategy.lcm,
            snapshot.extension_state.get(LCM_COMPONENT_ID),
        ) {
            coordinator.validate_import_state(&snapshot.id, &snapshot.history, state)?;
        }
        Ok(())
    };

    if let Some(snapshot) = snapshot {
        if &snapshot.id != session {
            return Err(RuntimeError::conflict(
                "session store returned another session's state",
            ));
        }
        crate::runtime::manifests::snapshot_planned_steps(snapshot)?;
        validate_strategy(snapshot)?;
    }
    if let Some(checkpoint) = checkpoint {
        checkpoint.validate()?;
        if &checkpoint.session != session {
            return Err(RuntimeError::conflict(
                "checkpoint store returned another session's state",
            ));
        }
        crate::runtime::manifests::snapshot_planned_steps(&checkpoint.snapshot)?;
        validate_strategy(&checkpoint.snapshot)?;
        if matches!(checkpoint.state, TurnState::CacheOperationTerminal { .. })
            && !checkpoint
                .snapshot
                .extension_state
                .contains_key(crate::cache::CACHE_MECHANISM_STATE_NAMESPACE)
        {
            return Err(RuntimeError::conflict(
                "terminal cache checkpoint is missing its protected cache extension",
            ));
        }
    }

    let (Some(ordinary), Some(checkpoint)) = (snapshot, checkpoint) else {
        return Ok(());
    };
    if matches!(checkpoint.state, TurnState::Terminal { .. }) {
        let mut canonical = ordinary.clone();
        merge_terminal_checkpoint_snapshot(&mut canonical, &checkpoint.snapshot, strategy.flat)?;
    } else {
        let mut protected = checkpoint.snapshot.clone();
        merge_newer_nonterminal_delegation_state(&mut protected, ordinary, strategy.flat)?;
        // This also validates both manifest-boundary records. Diagnostics are
        // not imported into the exact domain; the call is validation-only.
        carry_compatible_diagnostics(
            &mut protected,
            ordinary,
            crate::runtime::manifests::DEFAULT_MANIFEST_WINDOW,
        )?;
    }
    Ok(())
}

#[cfg(feature = "lcm")]
/// Validates the canonical LCM namespace or performs the one-time import of
/// the flat semantic-summary namespace before a live session handle
/// exists. The DAG commit is idempotent; if ordinary persistence fails after
/// that commit, a later resume adopts the exact existing node.
pub(super) async fn prepare_lcm_resume(
    shared: &RuntimeShared,
    persistence: &SessionPersistence,
    session: &SessionId,
    snapshot: &mut SessionSnapshot,
    policy: Option<crate::harness::LcmRecoveryPolicy>,
) -> Result<(Vec<HarnessEvent>, bool), RuntimeError> {
    let legacy = snapshot
        .extension_state
        .get(SEMANTIC_SUMMARY_COMPONENT_ID)
        .cloned();
    let current = snapshot.extension_state.get(LCM_COMPONENT_ID).cloned();
    let Some(coordinator) = shared.lcm.as_ref() else {
        return Ok((Vec::new(), false));
    };

    if let Some(current) = current {
        let validation = if !persistence.has_checkpoint_store() && persistence.has_session_store() {
            coordinator
                .validate_ordinary_resume_state(session, &snapshot.history, &current, policy)
                .await?
        } else {
            coordinator
                .validate_resume_state(session, &snapshot.history, &current, policy)
                .await?
        };
        let Some(repaired) = validation else {
            return Ok((Vec::new(), false));
        };
        snapshot
            .extension_state
            .insert(LCM_COMPONENT_ID.to_owned(), repaired);
        snapshot.updated = shared.clock.now();
        if persistence.has_session_store() {
            // A repaired successor is the new protected authority. Persist it
            // before constructing a live handle so a second crash cannot
            // discard the proof and repeat recovery work.
            initialize_boundary(snapshot)?;
            trim(&mut snapshot.manifests, shared.manifest_window);
            persistence.save_snapshot(snapshot).await?;
        }
        return Ok((Vec::new(), true));
    }

    let Some(legacy) = legacy else {
        // Resolve the host binding even for a fresh session so an invalid or
        // cross-session grant fails during construction, not at first use.
        let initialized = coordinator
            .claim_session(session, &snapshot.history, policy, true)
            .await?;
        let changed =
            policy.is_some() || initialized.state.is_some() || initialized.summary.is_some();
        snapshot.history = initialized.history;
        if let Some(state) = initialized.state {
            snapshot
                .extension_state
                .insert(LCM_COMPONENT_ID.to_owned(), state);
        }
        if let Some(summary) = initialized.summary {
            snapshot.extension_state.insert(
                crate::runtime::fork::SUMMARY_SEED_NAMESPACE.to_owned(),
                crate::runtime::fork::summary_state(summary),
            );
        }
        return Ok((Vec::new(), changed));
    };
    if !persistence.has_session_store() {
        return Err(RuntimeError::conflict(
            "legacy semantic-summary import requires durable session persistence",
        ));
    }
    let previous_binding = coordinator.timeline_binding(session)?;
    let initialized = coordinator
        .claim_session(session, &snapshot.history, policy, true)
        .await?;
    let replaced = coordinator.timeline_binding(session)?.timeline != previous_binding.timeline;
    if initialized.state.is_some() || initialized.summary.is_some() || replaced {
        snapshot.history = initialized.history;
        snapshot
            .extension_state
            .remove(SEMANTIC_SUMMARY_COMPONENT_ID);
        if let Some(state) = initialized.state {
            snapshot
                .extension_state
                .insert(LCM_COMPONENT_ID.to_owned(), state);
        }
        if let Some(summary) = initialized.summary {
            snapshot.extension_state.insert(
                crate::runtime::fork::SUMMARY_SEED_NAMESPACE.to_owned(),
                crate::runtime::fork::summary_state(summary),
            );
        }
        snapshot.updated = shared.clock.now();
        persistence.save_snapshot(snapshot).await?;
        return Ok((Vec::new(), true));
    }
    let patch = import_semantic_summary_v1(
        coordinator,
        session,
        &snapshot.history,
        &legacy,
        UsageDelta::new(),
    )
    .await?;
    if !patch.usage.is_empty() {
        return Err(RuntimeError::conflict(
            "legacy semantic-summary import attempted to duplicate accounted usage",
        ));
    }
    let replacement = patch.state.ok_or_else(|| {
        RuntimeError::internal("legacy semantic-summary import returned no replacement state")
    })?;
    snapshot
        .extension_state
        .remove(SEMANTIC_SUMMARY_COMPONENT_ID);
    snapshot
        .extension_state
        .insert(LCM_COMPONENT_ID.to_owned(), replacement.into_state());
    snapshot.updated = shared.clock.now();
    coordinator
        .validate_resume_state(
            session,
            &snapshot.history,
            snapshot
                .extension_state
                .get(LCM_COMPONENT_ID)
                .expect("replacement inserted above"),
            None,
        )
        .await?;

    // This snapshot makes the namespace replacement durable before a session
    // handle can accept work. An older terminal/non-terminal protected
    // checkpoint is reconciled by the narrow merge rules above. If this save
    // fails after the node commit, retry adopts the deterministic node and
    // attempts the replacement save again without another model call.
    initialize_boundary(snapshot)?;
    trim(&mut snapshot.manifests, shared.manifest_window);
    persistence.save_snapshot(snapshot).await?;
    Ok((patch.events, true))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CatalogRecordProgress {
    revision: u64,
    turns_used: u64,
    state_rank: u8,
    updated_at: u64,
    content: String,
}

fn delegation_catalog_is_newer(current: &Value, candidate: &Value) -> Result<bool, RuntimeError> {
    let current = parse_catalog_progress(current)?;
    let candidate = parse_catalog_progress(candidate)?;
    if candidate.next_child < current.next_child {
        return Ok(false);
    }

    let mut strictly_newer = candidate.next_child > current.next_child;
    for (child, current_record) in &current.children {
        let Some(candidate_record) = candidate.children.get(child) else {
            return Ok(false);
        };
        if candidate_record.revision < current_record.revision
            || candidate_record.turns_used < current_record.turns_used
            || candidate_record.updated_at < current_record.updated_at
        {
            return Ok(false);
        }
        if candidate_record.revision > current_record.revision
            || candidate_record.turns_used > current_record.turns_used
            || candidate_record.state_rank > current_record.state_rank
            || candidate_record.updated_at > current_record.updated_at
        {
            strictly_newer = true;
        } else if candidate_record == current_record {
            // Equal semantic watermarks must be byte-for-byte equivalent;
            // otherwise neither store can prove which protected catalog is
            // authoritative.
            continue;
        } else if candidate_record.content != current_record.content {
            return Err(RuntimeError::conflict(
                "delegation catalog snapshots have equal semantic watermarks but differ",
            ));
        }
    }
    if candidate.children.len() > current.children.len() {
        strictly_newer = true;
    }
    Ok(strictly_newer)
}

fn parse_catalog_progress(value: &Value) -> Result<CatalogProgress, RuntimeError> {
    let object = value
        .as_object()
        .ok_or_else(|| RuntimeError::conflict("durable child catalog is not a JSON object"))?;
    let next_child = object
        .get("next_child")
        .and_then(Value::as_u64)
        .ok_or_else(|| RuntimeError::conflict("durable child catalog has no next_child"))?;
    let children = object
        .get("children")
        .and_then(Value::as_array)
        .ok_or_else(|| RuntimeError::conflict("durable child catalog has no children"))?;
    let mut parsed = BTreeMap::new();
    for child in children {
        let child_object = child.as_object().ok_or_else(|| {
            RuntimeError::conflict("durable child catalog contains a non-object child")
        })?;
        let child_id = child_object
            .get("child")
            .and_then(Value::as_str)
            .ok_or_else(|| RuntimeError::conflict("durable child catalog child has no id"))?;
        let status = child_object
            .get("status")
            .and_then(Value::as_object)
            .ok_or_else(|| RuntimeError::conflict("durable child catalog child has no status"))?;
        let revision = child_object
            .get("revision")
            .and_then(Value::as_u64)
            .ok_or_else(|| RuntimeError::conflict("durable child catalog child has no revision"))?;
        let turns_used = status
            .get("turns_used")
            .and_then(Value::as_u64)
            .ok_or_else(|| RuntimeError::conflict("durable child status has no turns_used"))?;
        let updated_at = status
            .get("updated_at")
            .and_then(Value::as_u64)
            .ok_or_else(|| RuntimeError::conflict("durable child status has no updated_at"))?;
        let state_rank = match status.get("state").and_then(Value::as_str) {
            Some("running") => 1,
            Some("idle") => 2,
            Some("interrupted") => 3,
            Some("stopped" | "failed" | "expired") => 4,
            _ => 0,
        };
        let progress = CatalogRecordProgress {
            revision,
            turns_used,
            state_rank,
            updated_at,
            content: child.to_string(),
        };
        if parsed.insert(child_id.to_owned(), progress).is_some() {
            return Err(RuntimeError::conflict(
                "durable child catalog contains duplicate child identities",
            ));
        }
    }
    Ok(CatalogProgress {
        next_child,
        children: parsed,
    })
}

#[derive(Debug, Clone)]
struct CatalogProgress {
    next_child: u64,
    children: BTreeMap<String, CatalogRecordProgress>,
}

fn protected_outcome_state_is_newer(
    current: &Value,
    candidate: &Value,
) -> Result<bool, RuntimeError> {
    let current_object = current
        .as_object()
        .ok_or_else(|| RuntimeError::conflict("protected child outcomes are not a JSON object"))?;
    let candidate_object = candidate
        .as_object()
        .ok_or_else(|| RuntimeError::conflict("protected child outcomes are not a JSON object"))?;
    let current_revision = current_object
        .get("revision")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let candidate_revision = candidate_object
        .get("revision")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if candidate_revision != current_revision {
        return Ok(candidate_revision > current_revision);
    }
    if current == candidate {
        return Ok(false);
    }

    // Snapshots written before the explicit protected-state revision can still
    // be compared by the cursor's own monotonic revision. If both semantic
    // watermarks are equal but the protected payload differs, selecting one
    // would be guesswork; fail closed instead of resurrecting or dropping a
    // result.
    let current_cursor_revision = current_object
        .get("cursor")
        .and_then(|cursor| cursor.get("revision"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let candidate_cursor_revision = candidate_object
        .get("cursor")
        .and_then(|cursor| cursor.get("revision"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if candidate_cursor_revision != current_cursor_revision {
        return Ok(candidate_cursor_revision > current_cursor_revision);
    }
    Err(RuntimeError::conflict(
        "protected child outcome snapshots have equal semantic revisions but differ",
    ))
}
