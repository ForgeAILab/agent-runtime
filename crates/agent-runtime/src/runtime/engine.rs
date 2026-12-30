//! The immutable [`Runtime`] and its shared composition.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use agent_runtime_core::checkpoint::{CheckpointStore, TurnCheckpoint, TurnState};
use agent_runtime_core::clock::Clock;
use agent_runtime_core::error::RuntimeError;
use agent_runtime_core::event::RuntimeEvent;
use agent_runtime_core::ids::SessionId;
use agent_runtime_core::observer::EventObserver;
use agent_runtime_core::store::{SecretStore, SessionSnapshot, SessionStore};
#[cfg(feature = "lcm")]
use agent_runtime_core::usage::UsageDelta;
use serde_json::Value;

use crate::agent::driver::Driver;
use crate::cache::CacheMechanism;
use crate::delegation::{CHILD_CATALOG_NAMESPACE, CHILD_OUTCOME_CURSOR_NAMESPACE};
#[cfg(feature = "lcm")]
use crate::harness::{HarnessEvent, LcmCoordinator, import_semantic_summary_v1};
use crate::harness::{LCM_COMPONENT_ID, SEMANTIC_SUMMARY_COMPONENT_ID};
use crate::ids::IdMinter;
use crate::runtime::command::{
    COMMAND_SCHEMA_VERSION, CheckpointRecoveryPolicy, StartSession, StartSessionMode,
};
use crate::runtime::emitter::EventEmitter;
#[cfg(feature = "lcm")]
use crate::runtime::fork::ForkLcm;
use crate::runtime::inject::InjectionQueue;
use crate::runtime::journal::SessionPersistence;
use crate::runtime::manifests::{
    carry_compatible_diagnostics, initialize_boundary, trim, validate_boundary_pair,
};
use crate::runtime::session::{SessionHandle, SessionInner};
use crate::runtime::state::SessionState;

mod restore;

use restore::merge_newer_nonterminal_delegation_state;
#[cfg(feature = "lcm")]
use restore::prepare_lcm_resume;
pub(crate) use restore::{
    IDLE_BOUNDARY_NAMESPACE, SummaryStrategy, merge_terminal_checkpoint_snapshot,
    validate_legacy_import_records,
};

/// Removes a pending-fork intent from a fenced parent and makes the removal
/// durable in both stores. A failure leaves the parent fenced.
async fn clear_fork_intent(parent: &SessionHandle) -> Result<(), RuntimeError> {
    let removed = parent
        .inner()
        .execution
        .extension_state
        .lock()
        .expect("session extension state poisoned")
        .remove(crate::runtime::fork::PENDING_FORK_NAMESPACE);
    let cleared = async {
        parent.protect_session_boundary().await?;
        parent.persist().await
    }
    .await;
    if cleared.is_err() {
        // Durable state may still hold the intent; keep the live fence exact
        // so the same fork or `abort_fork` can repair it.
        if let Some(removed) = removed {
            parent
                .inner()
                .execution
                .extension_state
                .lock()
                .expect("session extension state poisoned")
                .insert(crate::runtime::fork::PENDING_FORK_NAMESPACE.into(), removed);
        }
    }
    cleared
}

/// The shared, immutable composition behind a [`Runtime`].
#[derive(Debug, Clone)]
pub struct RuntimeShared {
    pub(crate) driver: Driver,
    /// Provider-bound cache mechanism shared by the Runtime's sessions.
    pub(crate) cache: Arc<CacheMechanism>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) session_store: Option<Arc<dyn SessionStore>>,
    pub(crate) checkpoint_store: Option<Arc<dyn CheckpointStore>>,
    pub(crate) secret_store: Option<Arc<dyn SecretStore>>,
    pub(crate) observers: Arc<[Arc<dyn EventObserver>]>,
    pub(crate) event_buffer: usize,
    pub(crate) shutdown_timeout_ms: u64,
    pub(crate) injection_queue_limit: usize,
    pub(crate) active_sessions: Arc<ActiveSessionRegistry>,
    #[cfg(feature = "lcm")]
    /// The explicitly configured LCM coordinator, retained so resume/import
    /// paths use the same host-authorized component allocation as the sealed
    /// history projector and turn-commit hook.
    pub(crate) lcm: Option<Arc<LcmCoordinator>>,
    #[cfg(feature = "lcm")]
    pub(crate) soft_on_turn_boundary: bool,
    pub(crate) manifest_window: std::num::NonZeroUsize,
}

/// In-process lease table preventing two handles from restoring and minting
/// identities for the same logical session concurrently.
#[derive(Debug, Default)]
pub(crate) struct ActiveSessionRegistry {
    sessions: Mutex<BTreeSet<SessionId>>,
    handles: Mutex<BTreeMap<SessionId, Weak<SessionInner>>>,
}

impl ActiveSessionRegistry {
    fn acquire(self: &Arc<Self>, session: &SessionId) -> Result<ActiveSessionLease, RuntimeError> {
        let mut sessions = self.sessions.lock().expect("active sessions poisoned");
        if !sessions.insert(session.clone()) {
            return Err(RuntimeError::conflict(format!(
                "session `{session}` is already active in this runtime"
            )));
        }
        Ok(ActiveSessionLease {
            registry: Arc::downgrade(self),
            session: session.clone(),
            released: AtomicBool::new(false),
        })
    }

    fn release(&self, session: &SessionId) {
        self.sessions
            .lock()
            .expect("active sessions poisoned")
            .remove(session);
        self.handles
            .lock()
            .expect("active handles poisoned")
            .remove(session);
    }
}

/// One idempotently releasable active-session lease.
#[derive(Debug)]
pub(crate) struct ActiveSessionLease {
    registry: Weak<ActiveSessionRegistry>,
    session: SessionId,
    released: AtomicBool,
}

impl ActiveSessionLease {
    pub(crate) fn release(&self) {
        if self.released.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(registry) = self.registry.upgrade() {
            registry.release(&self.session);
        }
    }
}

impl Drop for ActiveSessionLease {
    fn drop(&mut self) {
        self.release();
    }
}

/// An embeddable, in-process agent runtime.
///
/// A `Runtime` is cheap to clone (shared immutable state) and starts sessions
/// without any daemon. Build one with
/// [`RuntimeBuilder`](crate::runtime::RuntimeBuilder).
#[derive(Debug, Clone)]
pub struct Runtime {
    shared: Arc<RuntimeShared>,
}

impl Runtime {
    /// Captures this composition's validated model services for an ordered
    /// fallback chain. Session state and tool authority are never imported.
    pub fn model_route(&self, first_response_timeout_ms: Option<u64>) -> super::ModelRoute {
        self.shared.driver.model_route(first_response_timeout_ms)
    }

    pub(crate) fn from_shared(shared: Arc<RuntimeShared>) -> Self {
        Self { shared }
    }

    pub(crate) async fn session_exists(&self, id: &SessionId) -> Result<bool, RuntimeError> {
        if let Some(store) = &self.shared.session_store {
            let counterpart = self
                .shared
                .checkpoint_store
                .as_ref()
                .and_then(|store| store.journal());
            if SessionPersistence::load_snapshot_view(store, counterpart, id)
                .await?
                .is_some()
            {
                return Ok(true);
            }
        }
        if let Some(store) = &self.shared.checkpoint_store {
            let counterpart = self
                .shared
                .session_store
                .as_ref()
                .and_then(|store| store.journal());
            if SessionPersistence::load_checkpoint_view(store, counterpart, id)
                .await?
                .is_some()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The injected secret store, if any (hosts use it to resolve credentials).
    pub fn secret_store(&self) -> Option<&Arc<dyn SecretStore>> {
        self.shared.secret_store.as_ref()
    }

    /// The neutral provider-cache mechanism facade. Hosts decide whether and
    /// when to submit an operation; Runtime only enforces its safety contract.
    pub fn cache(&self) -> &Arc<CacheMechanism> {
        &self.shared.cache
    }

    /// Forks an idle session, persists its successor and supersedes the parent.
    /// The host resolver authorizes each LCM binding; no provider call occurs.
    pub async fn fork_session(
        &self,
        request: crate::runtime::ForkSession,
    ) -> Result<SessionHandle, RuntimeError> {
        use crate::runtime::fork::{
            ForkReservation, ForkSeed, PENDING_FORK_NAMESPACE, SUMMARY_SEED_NAMESPACE,
            SUPERSEDED_NAMESPACE, seed_history, summary_state,
        };
        if request.from == request.new_id || request.new_id.as_str().trim().is_empty() {
            return Err(RuntimeError::conflict(
                "fork requires a fresh nonempty successor id",
            ));
        }
        if self.shared.session_store.is_none() || self.shared.checkpoint_store.is_none() {
            return Err(RuntimeError::conflict(
                "fork requires session and protected checkpoint stores",
            ));
        }
        let durable_parent = self
            .shared
            .checkpoint_store
            .as_ref()
            .expect("checked store")
            .clone();
        let counterpart = self
            .shared
            .session_store
            .as_ref()
            .and_then(|store| store.journal());
        let durable_parent =
            SessionPersistence::load_checkpoint_view(&durable_parent, counterpart, &request.from)
                .await?;
        if let Some(snapshot) = durable_parent
            .as_ref()
            .map(|checkpoint| &checkpoint.snapshot)
            && snapshot
                .extension_state
                .get(SUPERSEDED_NAMESPACE)
                .is_some_and(|state| state.value == serde_json::json!(request.new_id))
        {
            if snapshot
                .extension_state
                .get(PENDING_FORK_NAMESPACE)
                .is_none_or(|state| {
                    state.value != serde_json::to_value(&request).expect("fork request serializes")
                })
            {
                return Err(RuntimeError::conflict("completed fork request differs"));
            }
            let live_child = self
                .shared
                .active_sessions
                .handles
                .lock()
                .expect("active handles poisoned")
                .get(&request.new_id)
                .and_then(Weak::upgrade);
            return match live_child {
                Some(inner) => Ok(SessionHandle::new(inner)),
                None => {
                    self.start_session(
                        StartSession::resume(request.new_id)
                            .with_checkpoint_recovery(CheckpointRecoveryPolicy::Defer),
                    )
                    .await
                }
            };
        }
        let live = self
            .shared
            .active_sessions
            .handles
            .lock()
            .expect("active handles poisoned")
            .get(&request.from)
            .and_then(Weak::upgrade);
        let parent = match live {
            Some(inner) => SessionHandle::new(inner),
            None => {
                self.start_session_with_parent(
                    StartSession::resume(request.from.clone())
                        .with_checkpoint_recovery(CheckpointRecoveryPolicy::Defer),
                    None,
                    true,
                )
                .await?
            }
        };
        if parent.inner().shared.session_store.is_none()
            || parent.inner().shared.checkpoint_store.is_none()
        {
            return Err(RuntimeError::conflict(
                "fork source requires durable session and protected stores",
            ));
        }
        let serialized_request = serde_json::to_value(&request)?;
        let pending = parent
            .inner()
            .execution
            .extension_state
            .lock()
            .expect("session extension state poisoned")
            .get(PENDING_FORK_NAMESPACE)
            .cloned();
        if pending
            .as_ref()
            .is_some_and(|pending| pending.value != serialized_request)
        {
            return Err(RuntimeError::conflict(
                "a different fork is pending for this parent",
            ));
        }
        // Reserve the same admission boundary as turns and cache operations.
        let _turn_gate = parent
            .inner()
            .turn_gate
            .try_lock()
            .map_err(|_| RuntimeError::conflict("fork parent is busy"))?;
        let _cache_gate = parent
            .inner()
            .cache_gate
            .try_lock()
            .map_err(|_| RuntimeError::conflict("fork parent has active cache work"))?;
        {
            let _admission = parent
                .inner()
                .admission_gate
                .lock()
                .expect("admission gate poisoned");
            let mut turns = parent.inner().turns.lock().expect("session turns poisoned");
            if (turns.shutting_down && pending.is_none())
                || turns.count != 0
                || parent.inner().cache_active.load(Ordering::Acquire) != 0
                || parent
                    .inner()
                    .idle_compaction_inflight
                    .load(Ordering::Acquire)
                || parent
                    .inner()
                    .delegation_coordinator_active
                    .load(Ordering::Acquire)
                || parent
                    .inner()
                    .goal_controller_active
                    .load(Ordering::Acquire)
            {
                return Err(RuntimeError::conflict("fork parent is busy or superseded"));
            }
            turns.shutting_down = true;
        }
        let mut reservation = ForkReservation {
            inner: parent.inner().clone(),
            retain: pending.is_some(),
        };
        async {
            if !parent.idle_checkpoint_is_safe().await? {
                return Err(RuntimeError::conflict(
                    "fork parent has unfinished protected work",
                ));
            }
            #[cfg(feature = "lcm")]
            let persisted_lcm = parent
                .inner()
                .execution
                .extension_state
                .lock()
                .expect("session extension state poisoned")
                .get(LCM_COMPONENT_ID)
                .cloned();
            #[cfg(feature = "lcm")]
            if let Some(coordinator) = &self.shared.lcm {
                coordinator.validate_fork_source(parent.id(), persisted_lcm.as_ref())?;
            }
            // Every deterministic check runs before durable fork intent, so a
            // fork that can never complete leaves the parent untouched.
            let history = seed_history(&request.seed, &parent.history())?;
            #[cfg(feature = "lcm")]
            let mut history = history;
            #[cfg(feature = "lcm")]
            let continue_lcm = request.lcm == ForkLcm::Continue && self.shared.lcm.is_some();
            #[cfg(feature = "lcm")]
            if continue_lcm {
                match &request.seed {
                    // Continue adopts the timeline's complete canonical history,
                    // which is exactly the FromIndex(0) suffix.
                    ForkSeed::Empty | ForkSeed::FromIndex(0) => history.clear(),
                    ForkSeed::FromIndex(_) => {
                        return Err(RuntimeError::conflict(
                            "Continue adopts the complete timeline; a history suffix requires NewTimeline",
                        ));
                    }
                    ForkSeed::Summary(_) => {
                        return Err(RuntimeError::conflict(
                            "Continue carries the timeline's own summaries; a Summary seed requires NewTimeline",
                        ));
                    }
                }
            }
            let child_exists = self.session_exists(&request.new_id).await?;
            if pending.is_none()
                && (child_exists
                    || self
                        .shared
                        .active_sessions
                        .sessions
                        .lock()
                        .expect("active sessions poisoned")
                        .contains(&request.new_id))
            {
                return Err(RuntimeError::conflict("fork successor already exists"));
            }
            #[cfg(feature = "lcm")]
            if !child_exists {
                // Resolver hooks, replacement emptiness and claim support. A
                // replacement binding left behind by a later failure is empty
                // and is reused by the identical retry.
                if let Some(lcm) = &self.shared.lcm
                    && let Err(error) = lcm
                        .fork_binding(
                            &request.from,
                            &request.new_id,
                            request.lcm,
                            persisted_lcm.as_ref(),
                        )
                        .await
                    {
                        // A repair attempt already holds a durable intent.
                        if pending.is_some()
                            && self
                                .roll_back_fork_intent(
                                    &parent,
                                    &request.new_id,
                                    continue_lcm,
                                    persisted_lcm.as_ref(),
                                )
                                .await
                        {
                            reservation.retain = false;
                        }
                        return Err(error);
                    }
            }
            if pending.is_none() {
                parent
                    .inner()
                    .execution
                    .extension_state
                    .lock()
                    .expect("session extension state poisoned")
                    .insert(
                        PENDING_FORK_NAMESPACE.into(),
                        agent_runtime_core::store::VersionedSessionState::new(
                            agent_runtime_registry::RegistryRevision::new("session-fork-pending-1"),
                            serialized_request.clone(),
                        ),
                    );
                // An ambiguous write still leaves this live parent fenced.
                reservation.retain = true;
                let fenced = async {
                    parent.protect_session_boundary().await?;
                    parent.persist().await
                }
                .await;
                if let Err(error) = fenced {
                    if clear_fork_intent(&parent).await.is_ok() {
                        reservation.retain = false;
                    }
                    return Err(error);
                }
            }
            let created = async {
                let child = if child_exists {
                    let live_child = self
                        .shared
                        .active_sessions
                        .handles
                        .lock()
                        .expect("active handles poisoned")
                        .get(&request.new_id)
                        .and_then(Weak::upgrade);
                    match live_child {
                        Some(inner) => SessionHandle::new(inner),
                        None => {
                            self.start_session(
                                StartSession::resume(request.new_id.clone())
                                    .with_checkpoint_recovery(CheckpointRecoveryPolicy::Defer),
                            )
                            .await?
                        }
                    }
                } else {
                    let start = StartSession::create(request.new_id.clone(), history);
                    #[cfg(feature = "lcm")]
                    let start = if continue_lcm {
                        start.with_lcm_policy(crate::harness::LcmRecoveryPolicy::Adopt)
                    } else { start };
                    self.start_session(start).await?
                };
                if matches!(request.seed, ForkSeed::FromIndex(0))
                    && let Some(state) = parent.extension_state(SEMANTIC_SUMMARY_COMPONENT_ID)
                {
                    let forked = crate::harness::fork_summary(&state, child.id())?;
                    child.inner().execution.extension_state.lock()
                        .expect("session extension state poisoned")
                        .insert(SEMANTIC_SUMMARY_COMPONENT_ID.into(), forked);
                }
                if let ForkSeed::Summary(summary) = &request.seed {
                    child
                        .inner()
                        .execution
                        .extension_state
                        .lock()
                        .expect("session extension state poisoned")
                        .insert(
                            SUMMARY_SEED_NAMESPACE.into(),
                            summary_state(summary.clone()),
                        );
                }
                // Protect the seed before ordinary persistence can redact it.
                child.protect_session_boundary().await?;
                child.persist().await?;
                Ok::<_, RuntimeError>(child)
            }
            .await;
            let child = match created {
                Ok(child) => child,
                Err(error) => {
                    if self
                        .roll_back_fork_intent(
                            &parent,
                            &request.new_id,
                            #[cfg(feature = "lcm")]
                            continue_lcm,
                            #[cfg(feature = "lcm")]
                            persisted_lcm.as_ref(),
                        )
                        .await
                    {
                        reservation.retain = false;
                    }
                    return Err(error);
                }
            };
            let _persist = parent.inner().persist_gate.lock().await;
            parent
                .inner()
                .execution
                .extension_state
                .lock()
                .expect("session extension state poisoned")
                .insert(
                    SUPERSEDED_NAMESPACE.into(),
                    agent_runtime_core::store::VersionedSessionState::new(
                        agent_runtime_registry::RegistryRevision::new("session-superseded-1"),
                        serde_json::json!(request.new_id),
                    )
                    .redaction_safe(),
                );
            parent.protect_session_boundary().await?;
            parent.persist_locked().await?;
            Ok(child)
        }
        .await
    }

    /// Rolls a pending fork intent back while nothing durable belongs to the
    /// successor yet. Once it persisted, or claimed the parent's timeline under
    /// Continue, only the same request repairs. Returns whether the intent is
    /// durably cleared.
    async fn roll_back_fork_intent(
        &self,
        parent: &SessionHandle,
        new_id: &SessionId,
        #[cfg(feature = "lcm")] continue_lcm: bool,
        #[cfg(feature = "lcm")] persisted_lcm: Option<
            &agent_runtime_core::store::VersionedSessionState,
        >,
    ) -> bool {
        #[cfg(feature = "lcm")]
        let retains = match (&self.shared.lcm, continue_lcm) {
            (Some(lcm), true) => lcm
                .parent_retains_timeline(parent.id(), persisted_lcm)
                .await
                .unwrap_or(false),
            _ => true,
        };
        #[cfg(not(feature = "lcm"))]
        let retains = true;
        retains
            && !self.session_exists(new_id).await.unwrap_or(true)
            && clear_fork_intent(parent).await.is_ok()
    }

    /// Clears the protected pending-fork intent a crash left on `parent`.
    ///
    /// Allowed only while the successor owns nothing durable: no saved child
    /// session and, for `ForkLcm::Continue`, no claim on the parent's
    /// timeline. Otherwise retry the same `ForkSession` to complete it. A
    /// parent without a pending fork is left unchanged.
    pub async fn abort_fork(&self, parent: &SessionId) -> Result<(), RuntimeError> {
        use crate::runtime::fork::{ForkSession, PENDING_FORK_NAMESPACE};
        if self.shared.session_store.is_none() || self.shared.checkpoint_store.is_none() {
            return Err(RuntimeError::conflict(
                "fork abort requires session and protected checkpoint stores",
            ));
        }
        let live = self
            .shared
            .active_sessions
            .handles
            .lock()
            .expect("active handles poisoned")
            .get(parent)
            .and_then(Weak::upgrade);
        let handle = match live {
            Some(inner) => SessionHandle::new(inner),
            None => {
                self.start_session_with_parent(
                    StartSession::resume(parent.clone())
                        .with_checkpoint_recovery(CheckpointRecoveryPolicy::Defer),
                    None,
                    true,
                )
                .await?
            }
        };
        #[cfg(feature = "lcm")]
        let persisted_lcm;
        let pending = {
            let state = handle
                .inner()
                .execution
                .extension_state
                .lock()
                .expect("session extension state poisoned");
            #[cfg(feature = "lcm")]
            {
                persisted_lcm = state.get(LCM_COMPONENT_ID).cloned();
            }
            state.get(PENDING_FORK_NAMESPACE).cloned()
        };
        let Some(pending) = pending else {
            return Ok(());
        };
        let request: ForkSession = serde_json::from_value(pending.value)
            .map_err(|_| RuntimeError::conflict("pending fork intent is unreadable"))?;
        if self.session_exists(&request.new_id).await? {
            return Err(RuntimeError::conflict(
                "fork successor is saved; retry the same fork request to complete it",
            ));
        }
        #[cfg(feature = "lcm")]
        if let (Some(lcm), ForkLcm::Continue) = (&self.shared.lcm, request.lcm)
            && !lcm
                .parent_retains_timeline(parent, persisted_lcm.as_ref())
                .await?
        {
            return Err(RuntimeError::conflict(
                "fork successor claimed the parent timeline; retry the same fork request",
            ));
        }
        let _turn_gate = handle
            .inner()
            .turn_gate
            .try_lock()
            .map_err(|_| RuntimeError::conflict("fork parent is busy"))?;
        clear_fork_intent(&handle).await?;
        handle
            .inner()
            .turns
            .lock()
            .expect("session turns poisoned")
            .shutting_down = false;
        Ok(())
    }

    /// Starts (or resumes) a session.
    pub async fn start_session(
        &self,
        request: StartSession,
    ) -> Result<SessionHandle, RuntimeError> {
        crate::journal_profile_scope!("rt.runtime.start_session", {
            if request.mode == StartSessionMode::Ephemeral {
                let mut shared = (*self.shared).clone();
                shared.driver = shared.driver.without_persistence();
                shared.session_store = None;
                shared.checkpoint_store = None;
                return Self::from_shared(Arc::new(shared))
                    .start_session_with_parent(request, None, false)
                    .await;
            }
            self.start_session_with_parent(request, None, false).await
        })
    }

    /// Starts a delegated child session attributed to `parent`.
    ///
    /// A host may compose this runtime without stores for an ephemeral child,
    /// or provide an explicit child session id plus stores for durable
    /// rebinding. The private parent-bound entry point prevents arbitrary
    /// callers from adopting another parent's child session.
    pub(crate) async fn start_child_session(
        &self,
        request: StartSession,
        parent: SessionId,
    ) -> Result<SessionHandle, RuntimeError> {
        self.start_session_with_parent(request, Some(parent), false)
            .await
    }

    async fn start_session_with_parent(
        &self,
        request: StartSession,
        parent: Option<SessionId>,
        archive_for_fork: bool,
    ) -> Result<SessionHandle, RuntimeError> {
        if request.schema_version != COMMAND_SCHEMA_VERSION {
            return Err(RuntimeError::config(format!(
                "unsupported StartSession schema version {}; expected {}",
                request.schema_version, COMMAND_SCHEMA_VERSION
            )));
        }
        let explicit_id = request.session_id.is_some();
        if request.mode == StartSessionMode::Resume && (!explicit_id || !request.seed.is_empty()) {
            return Err(RuntimeError::conflict(
                "resume requires an id and forbids seed history",
            ));
        }
        #[cfg(not(feature = "lcm"))]
        if request.lcm_policy.is_some() {
            return Err(RuntimeError::config(
                "LCM recovery requires the `lcm` feature",
            ));
        }
        #[cfg(feature = "lcm")]
        if request.lcm_policy == Some(crate::harness::LcmRecoveryPolicy::Adopt)
            && !request.seed.is_empty()
        {
            // Adopt seeds canonical history from the claimed timeline; a host
            // seed would otherwise be discarded.
            return Err(RuntimeError::conflict(
                "Adopt takes history from the claimed timeline and forbids seed history",
            ));
        }
        if request.mode != StartSessionMode::Resume && request.resume_identity_floor.is_some() {
            return Err(RuntimeError::conflict(
                "identity floors apply only to resume",
            ));
        }
        if !explicit_id && request.resume_identity_floor.is_some() {
            return Err(RuntimeError::config(
                "a resume identity floor requires an explicit session id",
            ));
        }
        let resume_identity_floor = request.resume_identity_floor.clone();
        let checkpoint_recovery = request.checkpoint_recovery;
        let session_id = request
            .session_id
            .unwrap_or_else(|| SessionId::new(format!("session-{}", uuid::Uuid::new_v4())));
        let active_session_lease = self.shared.active_sessions.acquire(&session_id)?;
        // An ephemeral session keeps LCM in memory: it never claims or writes
        // the host's durable timeline for this id.
        #[cfg(feature = "lcm")]
        let ephemeral_lcm = match (request.mode, self.shared.lcm.as_ref()) {
            (StartSessionMode::Ephemeral, Some(coordinator)) => {
                Some(coordinator.register_ephemeral(&session_id)?)
            }
            _ => None,
        };

        let strategy = SummaryStrategy {
            flat: self.shared.driver.semantic_summary_revision().is_some(),
            #[cfg(feature = "lcm")]
            lcm: self.shared.lcm.clone(),
        };
        let opened_persistence = Box::pin(SessionPersistence::open(
            session_id.clone(),
            explicit_id,
            request.mode == StartSessionMode::Resume,
            &strategy,
            self.shared.session_store.clone(),
            self.shared.checkpoint_store.clone(),
        ))
        .await?;
        let persistence = opened_persistence.persistence;
        let startup_persistence = persistence.clone();
        // Boxed: this body is ~30 KB as a future, and every session start and
        // child spawn awaits it; inline, debug builds overflow 2 MiB stacks.
        let startup_result = Box::pin(async move {
        #[cfg(feature = "test-support")]
        let _profile_restore = agent_runtime_core::journal::profile::timer("rt.runtime.restore_context");

        // Resume only when the caller explicitly supplied the identity. A
        // freshly minted id must never silently load an older snapshot.
        let mut state = SessionState::with_history(request.seed);
        let mut identity = Default::default();
        let mut extension_state: BTreeMap<
            String,
            agent_runtime_core::store::VersionedSessionState,
        > = BTreeMap::new();
        let snapshot = opened_persistence.snapshot;
        let checkpoint = opened_persistence.checkpoint;
        let resumed = snapshot.is_some() || checkpoint.is_some();
        match request.mode {
            StartSessionMode::Create if resumed => {
                return Err(RuntimeError::conflict("create requires a fresh session id"));
            }
            StartSessionMode::Resume if !resumed => {
                return Err(RuntimeError::not_found("resume session was not found"));
            }
            _ => {}
        }
        if let Some(snapshot) = &snapshot {
            crate::runtime::manifests::snapshot_planned_steps(snapshot)?;
        }
        if let Some(checkpoint) = &checkpoint {
            checkpoint.validate()?;
            crate::runtime::manifests::snapshot_planned_steps(&checkpoint.snapshot)?;
            if checkpoint.session != session_id {
                return Err(RuntimeError::conflict(
                    "checkpoint store returned another session's state",
                ));
            }
            if matches!(checkpoint.state, TurnState::CacheOperationTerminal { .. })
                && !checkpoint
                    .snapshot
                    .extension_state
                    .contains_key(crate::cache::CACHE_MECHANISM_STATE_NAMESPACE)
            {
                // A terminal cache checkpoint without its idempotency
                // extension cannot prove that a later operation id was
                // already completed.  Fail closed at startup rather than
                // allowing a host to replay provider work after a crash.
                return Err(RuntimeError::conflict(
                    "terminal cache checkpoint is missing its protected cache extension",
                ));
            }
        }
        let external_interrupted = request.checkpoint_recovery != CheckpointRecoveryPolicy::Defer
            && checkpoint.as_ref().is_some_and(|checkpoint| {
                self.shared
                    .driver
                    .interrupts_external_checkpoint(checkpoint)
            });
        let recovery_deferred = !external_interrupted
            && matches!(
                (&checkpoint_recovery, &checkpoint),
                (
                    CheckpointRecoveryPolicy::DeferPendingInteraction,
                    Some(TurnCheckpoint {
                        state: TurnState::AwaitingInteraction { response: None, .. },
                        ..
                    })
                )
            );
        // ResumeOrInterrupt and unreenterable external turns may rebuild an
        // unfinished turn's abilities: execution is finalized, never resumed.
        // Cache-operation checkpoints keep their separate idempotency rules.
        let allow_interrupted_rebase = (checkpoint_recovery
            == CheckpointRecoveryPolicy::ResumeOrInterrupt
            || external_interrupted)
            && checkpoint.as_ref().is_some_and(|checkpoint| {
                !checkpoint.state.is_terminal()
                    && !matches!(
                        checkpoint.state,
                        TurnState::CacheOperationPrepared { .. }
                            | TurnState::CacheOperationStarted { .. }
                            | TurnState::CacheOperationResultReady { .. }
                    )
            });
        let rebase_completed_activation = !recovery_deferred
            && match checkpoint.as_ref() {
                Some(checkpoint) => checkpoint.state.is_terminal(),
                None => snapshot.is_some(),
            };
        // A protected non-terminal checkpoint is newer and more exact than
        // the last completed SessionStore summary. Once the checkpoint is
        // terminal, SessionStore remains authoritative for the canonical
        // conversation, accounting, manifests, and monotonic identity. Its
        // host policy may intentionally omit sensitive extension namespaces,
        // though, so the protected terminal copy overlays those exact values
        // after compatibility validation.
        let snapshot = match (&checkpoint, snapshot) {
            (Some(checkpoint), Some(mut snapshot))
                if matches!(checkpoint.state, TurnState::Terminal { .. }) =>
            {
                merge_terminal_checkpoint_snapshot(
                    &mut snapshot,
                    &checkpoint.snapshot,
                    strategy.flat,
                )?;
                Some(snapshot)
            }
            (Some(checkpoint), Some(snapshot))
                if matches!(checkpoint.state, TurnState::CacheOperationTerminal { .. }) =>
            {
                // A cache terminal checkpoint is the canonical protected
                // boundary for the cache operation. The ordinary SessionStore
                // may still lag because its final save follows the protected
                // lifecycle barrier; retain only newer delegation namespaces
                // and never require stale usage/history equality here.
                let mut protected = checkpoint.snapshot.clone();
                merge_newer_nonterminal_delegation_state(
                    &mut protected,
                    &snapshot,
                    strategy.flat,
                )?;
                carry_compatible_diagnostics(
                    &mut protected,
                    &snapshot,
                    self.shared.manifest_window,
                )?;
                // The ordinary store may have durably minted unrelated
                // request/event identities after the cache ResultReady
                // boundary. Preserve that monotonic floor without allowing
                // its stale cache extension or usage projection to override
                // the protected terminal operation.
                protected.identity.advance_to_floor(&snapshot.identity);
                Some(protected)
            }
            (Some(checkpoint), Some(snapshot)) => {
                let mut protected = checkpoint.snapshot.clone();
                merge_newer_nonterminal_delegation_state(
                    &mut protected,
                    &snapshot,
                    strategy.flat,
                )?;
                carry_compatible_diagnostics(
                    &mut protected,
                    &snapshot,
                    self.shared.manifest_window,
                )?;
                // The protected cache projection owns lifecycle/result state,
                // but an ordinary save may have minted unrelated request,
                // turn, attempt, tool, or event identities while the cache
                // checkpoint was in flight. Preserve that monotonic floor
                // without allowing stale ordinary cache/usage fields to
                // override the protected snapshot.
                protected.identity.advance_to_floor(&snapshot.identity);
                Some(protected)
            }
            (Some(checkpoint), None) => Some(checkpoint.snapshot.clone()),
            (None, snapshot) => snapshot,
        };
        if snapshot.as_ref().is_some_and(|snapshot| {
            snapshot
                .extension_state
                .contains_key(crate::runtime::fork::SUPERSEDED_NAMESPACE)
        }) {
            return Err(RuntimeError::conflict("session is superseded"));
        }
        let fork_pending = snapshot.as_ref().is_some_and(|snapshot| {
            snapshot
                .extension_state
                .contains_key(crate::runtime::fork::PENDING_FORK_NAMESPACE)
        });
        if fork_pending && !archive_for_fork {
            return Err(RuntimeError::conflict(
                "session has a pending fork; retry the same fork request",
            ));
        }
        if let Some(canonical) = &snapshot {
            strategy.validate(canonical)?;
        }
        #[cfg(feature = "lcm")]
        let (mut checkpoint, mut snapshot) = (checkpoint, snapshot);
        #[cfg(feature = "lcm")]
        let seed_before = snapshot.as_ref().is_some_and(|snapshot| {
            snapshot
                .extension_state
                .contains_key(crate::runtime::fork::SUMMARY_SEED_NAMESPACE)
        });
        #[cfg(feature = "lcm")]
        let mut fresh_seed = false;
        #[cfg(feature = "lcm")]
        let (lcm_resume_events, _) = if archive_for_fork {
            let canonical = snapshot
                .as_mut()
                .expect("fork source resume has a snapshot");
            if canonical
                .extension_state
                .contains_key(SEMANTIC_SUMMARY_COMPONENT_ID)
            {
                prepare_lcm_resume(
                    &self.shared,
                    persistence.as_ref(),
                    &session_id,
                    canonical,
                    request.lcm_policy,
                )
                .await?
            } else if let Some(coordinator) = &self.shared.lcm {
                coordinator.validate_fork_source(
                    &session_id,
                    canonical.extension_state.get(LCM_COMPONENT_ID),
                )?;
                (Vec::new(), false)
            } else if canonical.extension_state.contains_key(LCM_COMPONENT_ID) {
                return Err(RuntimeError::conflict(
                    "fork source requires its configured LCM coordinator",
                ));
            } else {
                (Vec::new(), false)
            }
        } else if let Some(canonical) = snapshot.as_mut() {
            let (events, repaired) = prepare_lcm_resume(
                &self.shared,
                persistence.as_ref(),
                &session_id,
                canonical,
                request.lcm_policy,
            )
            .await?;
            if repaired || !events.is_empty() {
                // Recovery must continue from the replacement namespace even
                // when the loaded protected checkpoint still contains schema
                // v1. The next checkpoint transition persists this exact
                // snapshot under a fresh state revision.
                if let Some(checkpoint) = checkpoint.as_mut() {
                    checkpoint.snapshot = canonical.clone();
                    checkpoint.validate()?;
                }
            }
            (events, repaired)
        } else if let Some(coordinator) = self.shared.lcm.as_ref() {
            let initialized = coordinator
                .claim_session(&session_id, state.history(), request.lcm_policy, false)
                .await?;
            state.replace_history(initialized.history);
            if let Some(lcm_state) = initialized.state {
                extension_state.insert(LCM_COMPONENT_ID.to_owned(), lcm_state);
            }
            if let Some(summary) = initialized.summary {
                extension_state.insert(
                    crate::runtime::fork::SUMMARY_SEED_NAMESPACE.to_owned(),
                    crate::runtime::fork::summary_state(summary),
                );
                fresh_seed = true;
            }
            (Vec::new(), false)
        } else {
            (Vec::new(), false)
        };
        // A U7 Fork seed generated by this start, on the create or the
        // resume path, is protected before ordinary storage may redact it.
        #[cfg(feature = "lcm")]
        let seed_generated = fresh_seed
            || (!seed_before
                && snapshot.as_ref().is_some_and(|snapshot| {
                    snapshot
                        .extension_state
                        .contains_key(crate::runtime::fork::SUMMARY_SEED_NAMESPACE)
                }));
        if let Some(mut snapshot) = snapshot {
            initialize_boundary(&mut snapshot)?;
            trim(&mut snapshot.manifests, self.shared.manifest_window);
            state.replace_history(snapshot.history);
            state.replace_usage(snapshot.usage);
            state.replace_manifests(snapshot.manifests);
            identity = snapshot.identity;
            extension_state = snapshot.extension_state;
        }
        if extension_state.contains_key(crate::runtime::fork::SUPERSEDED_NAMESPACE) {
            return Err(RuntimeError::conflict("session is superseded"));
        }
        extension_state
            .entry(crate::runtime::manifests::MANIFEST_BOUNDARY_NAMESPACE.to_owned())
            .or_insert_with(|| crate::runtime::manifests::boundary_record(0));
        if let Some(floor) = &resume_identity_floor {
            identity.advance_to_floor(floor);
        }

        self.shared.cache.restore_session(
            &session_id,
            extension_state.get(crate::cache::CACHE_MECHANISM_STATE_NAMESPACE),
        )?;

        let minter = Arc::new(IdMinter::from_state(&identity));
        let emitter = Arc::new(EventEmitter::new(
            session_id.clone(),
            minter.clone(),
            self.shared.clock.clone(),
            self.shared.observers.clone(),
            self.shared.event_buffer,
            identity.event_seq,
        ));
        emitter.restore_history_observations(crate::runtime::transcript::RetainedHistoryObservations::load(
            &extension_state, resumed, &session_id, state.history().len(),
        )?);
        let execution = Arc::new(
            self.shared
                .driver
                .new_session_execution_context(
                    session_id.clone(),
                    parent.clone(),
                    recovery_deferred,
                    rebase_completed_activation || allow_interrupted_rebase,
                    persistence.clone(),
                    extension_state,
                )
                .await?,
        );
        let interrupted_on_resume = checkpoint.as_ref().and_then(|checkpoint| {
            (external_interrupted
                || (allow_interrupted_rebase
                    && execution
                        .abilities
                        .as_ref()
                        .is_some_and(|abilities| abilities.rebased)))
            .then(|| checkpoint.turn.clone())
        });
        if interrupted_on_resume.is_some()
            && let Some(abilities) = &execution.abilities {
                abilities.discard_uncommitted_activation();
            }
        execution.live_snapshot.lock().expect("live snapshot poisoned").enable();
        let persist_gate = execution.persist_gate();

        let inner = Arc::new(SessionInner {
            shared: self.shared.clone(),
            id: session_id,
            parent,
            cancel: agent_runtime_core::cancel::Cancellation::new(),
            emitter,
            minter,
            state: Arc::new(Mutex::new(state)),
            execution,
            inbox: Arc::new(Mutex::new(InjectionQueue::new(
                self.shared.injection_queue_limit,
            ))),
            turn_gate: tokio::sync::Mutex::new(()),
            admission_gate: Mutex::new(()),
            cache_gate: tokio::sync::Mutex::new(()),
            persist_gate,
            cache_active: std::sync::atomic::AtomicUsize::new(0),
            cache_start_repairable: Mutex::new(Default::default()),
            turns: Mutex::new(Default::default()),
            turn_ready: tokio::sync::Notify::new(),
            turns_changed: tokio::sync::Notify::new(),
            shutdown_lock: tokio::sync::Mutex::new(false),
            active_session_lease,
            delegation_coordinator_active: AtomicBool::new(false),
            goal_controller_active: AtomicBool::new(false),
            user_submission_pending: std::sync::atomic::AtomicUsize::new(0),
            idle_compaction_inflight: AtomicBool::new(false),
            idle_compaction_attempted: AtomicBool::new(false),
            recovery_deferred,
            resumed,
            interrupted_on_resume: interrupted_on_resume.clone(),
            #[cfg(feature = "lcm")]
            _ephemeral_lcm: ephemeral_lcm,
        });

        inner.emitter.emit(None, RuntimeEvent::SessionStarted);
        self.shared
            .driver
            .emit_session_composition(&inner.emitter, &inner.execution);
        #[cfg(feature = "lcm")]
        for event in lcm_resume_events {
            inner.emitter.emit(None, event.into_runtime_event());
        }
        if interrupted_on_resume.is_some() {
            let checkpoint = checkpoint
                .as_ref()
                .expect("interrupted recovery has a checkpoint");
            self.shared
                .driver
                .finalize_interrupted_turn(
                    inner.state.clone(),
                    inner.execution.clone(),
                    inner.emitter.clone(),
                    inner.minter.clone(),
                    inner.cancel.child(),
                    inner.inbox.clone(),
                    checkpoint.clone(),
                    inner
                        .execution
                        .abilities
                        .as_ref()
                        .is_some_and(|abilities| abilities.rebased),
                )
                .await;
            // Never return a writable session until the interruption has a
            // durable terminal boundary. A failed save can be retried safely.
            let recovered = inner.execution.persistence.latest_checkpoint().await?;
            if !recovered
                .as_ref()
                .is_some_and(|saved| saved.turn == checkpoint.turn && saved.state.is_terminal())
            {
                return Err(RuntimeError::conflict(if external_interrupted {
                    "could not save the interrupted external turn; retry resume before submitting new work"
                } else {
                    "could not save the interrupted turn after tools changed; retry resume before submitting new work"
                }));
            }
            inner.execution.clear_turn(&checkpoint.turn);
        }
        self.shared
            .active_sessions
            .handles
            .lock()
            .expect("active handles poisoned")
            .insert(inner.id.clone(), Arc::downgrade(&inner));
        let session = SessionHandle::new(inner);
        #[cfg(feature = "lcm")]
        if seed_generated
            && persistence.has_checkpoint_store()
            && checkpoint
                .as_ref()
                .is_none_or(|checkpoint| checkpoint.state.is_terminal())
        {
            // U7 policy Fork can seed a session before any user turn. Protect
            // that exact body before ordinary storage may redact it. A
            // non-terminal checkpoint carries it in its resumed snapshot.
            session.protect_session_boundary().await?;
            session.persist().await?;
        }
        let checkpoint = if request.checkpoint_recovery != CheckpointRecoveryPolicy::Defer
            && !recovery_deferred
        {
            checkpoint.filter(|checkpoint| !checkpoint.state.is_terminal())
        } else {
            None
        };
        if let Some(checkpoint) = checkpoint.filter(|_| interrupted_on_resume.is_none()) {
            if matches!(
                checkpoint.state,
                TurnState::CacheOperationPrepared { .. }
                    | TurnState::CacheOperationStarted { .. }
                    | TurnState::CacheOperationResultReady { .. }
            ) {
                session.recover_cache_checkpoint(checkpoint).await?;
            } else {
                session.spawn_checkpoint_resume(checkpoint)?;
            }
        }
        Ok(session)
        })
        .await;
        if startup_result.is_err() {
            let _ = startup_persistence.close().await;
        }
        startup_result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_runtime_core::catalog::{ModelLimits, ResolvedModelProfile};
    use agent_runtime_core::provider::ModelId;
    use agent_runtime_provider::fake::FakeProvider;

    use crate::runtime::builder::RuntimeBuilder;

    fn runtime(allow_child_interaction: bool) -> Runtime {
        RuntimeBuilder::new(ModelId::new("fake"))
            .model_profile(ResolvedModelProfile::explicit(
                "fake",
                ModelId::new("fake"),
                ModelLimits::new(8_192, 8_192, 1_024),
            ))
            .provider(Arc::new(FakeProvider::text_reply("ok")))
            .allow_child_interaction(allow_child_interaction)
            .build()
            .unwrap()
    }

    #[test]
    fn session_start_futures_stay_small_enough_to_nest() {
        // Hosts await these inside their own deep futures (delegation spawns
        // a child session from a tool call). Debug builds copy nested futures
        // onto the stack, so an inline ~30 KB startup body overflowed 2 MiB
        // test and worker threads in Smith.
        const LIMIT: usize = 8 * 1024;
        let runtime = runtime(false);
        let root = runtime.start_session(StartSession::new());
        assert!(
            std::mem::size_of_val(&root) < LIMIT,
            "start_session future is {} bytes",
            std::mem::size_of_val(&root)
        );
        let child = runtime.start_child_session(StartSession::new(), SessionId::new("parent"));
        assert!(
            std::mem::size_of_val(&child) < LIMIT,
            "start_child_session future is {} bytes",
            std::mem::size_of_val(&child)
        );
    }

    #[tokio::test]
    async fn child_interaction_requires_explicit_host_policy() {
        let default_runtime = runtime(false);
        let root = default_runtime
            .start_session(StartSession::new())
            .await
            .unwrap();
        assert_ne!(
            root.inner().execution.interaction_disposition,
            agent_runtime_core::interaction::InteractionDisposition::Unavailable
        );
        let child = default_runtime
            .start_child_session(StartSession::new(), SessionId::new("parent-default"))
            .await
            .unwrap();
        assert_eq!(
            child.inner().execution.interaction_disposition,
            agent_runtime_core::interaction::InteractionDisposition::Unavailable
        );

        let opted_in_runtime = runtime(true);
        let opted_in_child = opted_in_runtime
            .start_child_session(StartSession::new(), SessionId::new("parent-opted-in"))
            .await
            .unwrap();
        assert_ne!(
            opted_in_child.inner().execution.interaction_disposition,
            agent_runtime_core::interaction::InteractionDisposition::Unavailable
        );
    }

    #[test]
    fn equal_timestamp_merges_newer_delegation_semantic_revisions_only() {
        let id = SessionId::new("merge-equal-time");
        let mut checkpoint = SessionSnapshot {
            id: id.clone(),
            history: vec![agent_runtime_core::content::Message::user(
                "checkpoint history",
            )],
            usage: Default::default(),
            identity: Default::default(),
            manifests: Vec::new(),
            extension_state: Default::default(),
            updated: agent_runtime_core::clock::Timestamp::ZERO,
        };
        let cursor_revision =
            agent_runtime_registry::RegistryRevision::new("child-outcome-cursor-2");
        checkpoint.extension_state.insert(
            CHILD_OUTCOME_CURSOR_NAMESPACE.to_owned(),
            agent_runtime_core::store::VersionedSessionState::new(
                cursor_revision.clone(),
                serde_json::json!({
                    "schema_version": 1,
                    "parent": id,
                    "revision": 7,
                    "cursor": {"parent": "merge-equal-time", "revision": 0, "consumed": []},
                    "outcomes": [],
                    "ready": []
                }),
            ),
        );
        checkpoint.extension_state.insert(
            CHILD_CATALOG_NAMESPACE.to_owned(),
            agent_runtime_core::store::VersionedSessionState::new(
                agent_runtime_registry::RegistryRevision::new("resumable-child-catalog-1"),
                serde_json::json!({"schema_version": 1, "next_child": 2, "children": []}),
            ),
        );

        let mut ordinary = checkpoint.clone();
        ordinary.history = vec![agent_runtime_core::content::Message::user(
            "ordinary history",
        )];
        ordinary.extension_state.insert(
            CHILD_OUTCOME_CURSOR_NAMESPACE.to_owned(),
            agent_runtime_core::store::VersionedSessionState::new(
                cursor_revision,
                serde_json::json!({
                    "schema_version": 1,
                    "parent": "merge-equal-time",
                    "revision": 8,
                    "cursor": {"parent": "merge-equal-time", "revision": 0, "consumed": []},
                    "outcomes": [],
                    "ready": []
                }),
            ),
        );
        ordinary.extension_state.insert(
            CHILD_CATALOG_NAMESPACE.to_owned(),
            agent_runtime_core::store::VersionedSessionState::new(
                agent_runtime_registry::RegistryRevision::new("resumable-child-catalog-1"),
                serde_json::json!({"schema_version": 1, "next_child": 3, "children": []}),
            ),
        );

        merge_newer_nonterminal_delegation_state(&mut checkpoint, &ordinary, false).unwrap();
        assert_eq!(checkpoint.history[0].joined_text(), "checkpoint history");
        assert_eq!(
            checkpoint.extension_state[CHILD_OUTCOME_CURSOR_NAMESPACE].value["revision"],
            serde_json::json!(8)
        );
        assert_eq!(
            checkpoint.extension_state[CHILD_CATALOG_NAMESPACE].value["next_child"],
            serde_json::json!(3)
        );
    }
}
