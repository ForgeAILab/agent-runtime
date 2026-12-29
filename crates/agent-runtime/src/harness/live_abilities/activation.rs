use super::*;

impl LiveAbilityRuntime {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn seal(
        mut tools: Vec<Arc<dyn Tool>>,
        descriptor_overrides: Vec<AbilityDescriptor>,
        abilities: Vec<Arc<dyn Ability>>,
        resolver: Arc<CapabilityResolver>,
        policy: Arc<dyn ActivationPolicy>,
        activation_context: ActivationContext,
        scope_inputs: ScopeInputs,
        budget: ActivationBudget,
    ) -> Result<SealedLiveAbilities, RuntimeError> {
        let protected = [
            CAPABILITY_SEARCH_TOOL_NAME,
            CAPABILITY_ACTIVATE_TOOL_NAME,
            agent_runtime_core::content::REGISTRY_CALL,
        ]
        .map(agent_runtime_core::tool::provider_tool_name);
        if tools.iter().any(|tool| {
            protected.contains(&agent_runtime_core::tool::provider_tool_name(
                &tool.spec().name,
            ))
        }) {
            return Err(RuntimeError::conflict(
                "registry.search, registry.activate and registry.call are protected runtime ability names",
            ));
        }
        tools.push(Arc::new(CapabilitySearchTool));
        tools.push(Arc::new(CapabilityActivateTool));

        let mut overrides = BTreeMap::new();
        for descriptor in descriptor_overrides {
            if descriptor.kind() != &AbilityKind::Tool {
                return Err(RuntimeError::config(format!(
                    "tool descriptor override `{}` must have kind `tool`",
                    descriptor.id()
                )));
            }
            if overrides
                .insert(descriptor.id().clone(), descriptor)
                .is_some()
            {
                return Err(RuntimeError::conflict(
                    "a tool descriptor override was registered more than once",
                ));
            }
        }

        for name in [CAPABILITY_SEARCH_TOOL_NAME, CAPABILITY_ACTIVATE_TOOL_NAME] {
            let descriptor = search_descriptor(&tools, name)?;
            overrides.insert(descriptor.id().clone(), descriptor);
        }

        let mut hub_builder = RegistryHubBuilder::new();
        for tool in &tools {
            let id = RegistryId::tool(tool.spec().name);
            let ability = match overrides.remove(&id) {
                Some(descriptor) => tool_ability_with_descriptor(tool.clone(), descriptor)
                    .map_err(RuntimeError::config)?,
                None => tool_ability(tool.clone()),
            };
            hub_builder.ability(ability);
        }
        if let Some((id, _)) = overrides.into_iter().next() {
            return Err(RuntimeError::config(format!(
                "tool descriptor override `{id}` has no registered executable tool"
            )));
        }
        for ability in abilities {
            hub_builder.ability(ability);
        }
        let hub = hub_builder
            .seal()
            .map_err(|error| RuntimeError::config(error.to_string()))?;

        let mut descriptor_builder = RegistryBuilder::new();
        for entry in hub.abilities().iter() {
            let descriptor = entry.payload().descriptor();
            descriptor_builder.declare(RegistryEntry::new(descriptor.card().clone(), descriptor));
        }
        let descriptors = descriptor_builder
            .seal()
            .map_err(|error| RuntimeError::config(error.to_string()))?;

        Ok(SealedLiveAbilities {
            runtime: Arc::new(Self {
                hub,
                descriptors,
                resolver,
                policy,
                activation_context,
                scope_inputs,
                budget,
                pinned: BTreeSet::new(),
            }),
            tools,
        })
    }

    pub(crate) fn set_pinned(&mut self, ids: impl IntoIterator<Item = RegistryId>) {
        self.pinned = ids.into_iter().collect();
    }

    pub(crate) fn snapshot_fingerprint(&self) -> Fingerprint {
        self.hub.fingerprint()
    }

    pub(crate) fn entry_count(&self) -> u32 {
        self.descriptors.len() as u32
    }

    pub(crate) async fn derive_session(
        &self,
        session: SessionId,
        parent: Option<SessionId>,
        interaction_ready: bool,
        pipeline: &HarnessPipeline,
        extension_state: &BTreeMap<String, VersionedSessionState>,
        rebase_completed: bool,
    ) -> Result<SessionAbilities, RuntimeError> {
        let mut inputs = self.scope_inputs.clone();
        if !interaction_ready {
            inputs = inputs.deny_id(RegistryId::tool(crate::harness::QUESTIONNAIRE_TOOL_NAME));
        }
        let mut scoped = self.hub.scoped(&inputs);
        let mut routing_hints = Vec::new();
        for resolver in pipeline.tool_view() {
            let descriptor = resolver.descriptor();
            let visible = scoped
                .agent_view()
                .abilities()
                .iter()
                .map(|entry| entry.id().clone())
                .collect();
            let patch = resolver
                .resolve(&ToolViewContext {
                    session: session.clone(),
                    parent: parent.clone(),
                    interaction_ready,
                    visible,
                    state: extension_state.get(descriptor.id().as_str()).cloned(),
                })
                .await?;
            for id in patch.deny {
                inputs = inputs.deny_id(id);
            }
            routing_hints.extend(patch.routing_hints);
            scoped = self.hub.scoped(&inputs);
        }
        routing_hints.sort();
        routing_hints.dedup();

        let agent_view = scoped.agent_view();
        let visible = agent_view.abilities();
        let mut filter = ViewFilter::new();
        for entry in self.descriptors.iter() {
            if visible.get(entry.id()).is_none() && !crate::hub::is_bootstrap(entry.id()) {
                filter = filter.deny_id(entry.id().clone());
            }
        }
        let descriptor_view = self.descriptors.view(&filter);

        let epochs = ActivationEpochs::new();
        let materialized = BTreeMap::new();
        let mut session = SessionAbilities {
            rebased: false,
            snapshot: self.snapshot_fingerprint(),
            scoped,
            descriptor_view,
            routing_hints,
            descriptors: self.descriptors.clone(),
            state: Arc::new(Mutex::new(SessionActivationState {
                epochs,
                materialized,
                initialized: false,
                prefix: None,
                pending: BTreeMap::new(),
                staged: BTreeMap::new(),
            })),
        };
        if let Some(persisted) = extension_state.get(ACTIVATION_STATE_NAMESPACE) {
            if rebase_completed && !self.persisted_scope_matches(&session, persisted)? {
                self.rebase_session_state(&session, persisted)?;
                session.rebased = true;
            } else {
                self.restore_session_state(&session, persisted)?;
            }
        } else {
            self.initialize_required(&session)?;
        }
        Ok(session)
    }
}

impl LiveAbilityRuntime {
    /// The schema/instruction tokens `already_active` capabilities already
    /// spend, resolved back through `view` the same way conflict checks do.
    ///
    /// [`crate::capability::select`] scores a candidate against a budget it
    /// starts consuming from zero: `already_active` counts toward conflict
    /// and dependency resolution there but deliberately not toward that
    /// call's budget, because the same function also serves the first
    /// selection of a turn, where nothing is active yet. Incremental staging
    /// is the other case, and it is this caller's job to hand `select` the
    /// budget that is actually left. Handing it the whole budget instead let
    /// a mid-turn `registry.search` stage a capability whose schema did fit
    /// on its own but pushed the activated set past the total — which the
    /// context planner then rejected as an unrecoverable turn failure rather
    /// than the "not enough budget" answer the model could have acted on.
    pub(super) fn active_context_tokens(
        &self,
        view: &RegistryView<AbilityDescriptor>,
        already_active: &[RegistryId],
    ) -> u32 {
        already_active
            .iter()
            .filter_map(|id| view.get(id))
            .map(|entry| entry.payload().context_cost().total_tokens())
            .fold(0u32, u32::saturating_add)
    }

    /// The share of the skill sub-budget the active skills already hold.
    pub(super) fn active_instruction_tokens(
        &self,
        view: &RegistryView<AbilityDescriptor>,
        already_active: &[RegistryId],
    ) -> u32 {
        already_active
            .iter()
            .filter_map(|id| view.get(id))
            .filter(|entry| entry.payload().kind() == &AbilityKind::Skill)
            .map(|entry| entry.payload().context_cost().total_tokens())
            .fold(0u32, u32::saturating_add)
    }

    pub(super) fn select(
        &self,
        view: &RegistryView<AbilityDescriptor>,
        query: &RoutingQuery,
        already_active: &[RegistryId],
        max_candidates: usize,
    ) -> (
        crate::capability::RetrievalResult,
        crate::capability::ActivationPlan,
    ) {
        let retrieval = self.resolver.retrieve(view, query);
        let plan = self.select_retrieved(view, &retrieval, already_active, max_candidates);
        (retrieval, plan)
    }

    pub(super) fn select_retrieved(
        &self,
        view: &RegistryView<AbilityDescriptor>,
        retrieval: &crate::capability::RetrievalResult,
        already_active: &[RegistryId],
        max_candidates: usize,
    ) -> crate::capability::ActivationPlan {
        let candidates = retrieval
            .candidates
            .iter()
            .filter(|candidate| !crate::hub::is_bootstrap(candidate.descriptor.id()))
            .filter(|candidate| {
                !(self.pinned.contains(candidate.descriptor.id())
                    && already_active.contains(candidate.descriptor.id()))
            })
            .take(max_candidates)
            .cloned()
            .collect::<Vec<_>>();
        // Saturating, not wrapping: an activated set already at or over the
        // budget leaves zero to spend, which admits nothing further rather
        // than wrapping into an effectively unbounded budget.
        let remaining_schema_tokens = self
            .budget
            .max_schema_tokens
            .saturating_sub(self.active_context_tokens(view, already_active));
        let remaining_candidates = self
            .budget
            .max_candidates
            .saturating_sub(
                already_active
                    .iter()
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .filter(|id| {
                        !self.pinned.contains(*id)
                            && *id != &RegistryId::tool(CAPABILITY_ACTIVATE_TOOL_NAME)
                    })
                    .count(),
            )
            .min(max_candidates);
        // The skill sub-budget is charged the same way: what the active
        // skills already hold is spent, and activation is monotonic, so a
        // skill bound early keeps its share for the rest of the session.
        let remaining_instruction_tokens = self
            .budget
            .max_instruction_tokens
            .saturating_sub(self.active_instruction_tokens(view, already_active));
        self.resolver.select(
            view,
            &candidates,
            &SelectionBudgets::new(
                remaining_schema_tokens,
                u32::MAX,
                u32::MAX,
                RiskLevel::High,
                remaining_candidates,
            )
            .with_instruction_budget(remaining_instruction_tokens),
            already_active,
        )
    }

    /// Explicit requests use the same dependency admission with only token
    /// budgets. Resolve unconstrained only to explain why a bounded admission
    /// failed; it never materializes or stages the diagnostic plan.
    pub(super) fn explicit_plan(
        &self,
        session: &SessionAbilities,
        descriptor: &AbilityDescriptor,
        held: &[RegistryId],
    ) -> Result<crate::capability::ActivationPlan, RuntimeError> {
        let used = self.active_context_tokens(&session.descriptor_view, held);
        let instructions = self.active_instruction_tokens(&session.descriptor_view, held);
        let budgets = SelectionBudgets::new(
            self.budget.max_schema_tokens.saturating_sub(used),
            u32::MAX,
            u32::MAX,
            RiskLevel::High,
            usize::MAX,
        )
        .with_instruction_budget(
            self.budget
                .max_instruction_tokens
                .saturating_sub(instructions),
        );
        match crate::capability::selection::select_explicit_with_budgets(
            &session.descriptor_view,
            descriptor,
            held,
            &budgets,
        ) {
            Ok(plan) => Ok(plan),
            Err(reason) => {
                if let Ok(plan) = crate::capability::selection::select_explicit(
                    &session.descriptor_view,
                    descriptor,
                    held,
                ) {
                    let required = used.saturating_add(plan.used_context_tokens);
                    if required > self.budget.max_schema_tokens {
                        return Err(RuntimeError::config(format!(
                            "max_schema_tokens budget {} requires {required} tokens",
                            self.budget.max_schema_tokens
                        )));
                    }
                    let required = plan
                        .bindings
                        .iter()
                        .filter(|b| b.descriptor.kind() == &AbilityKind::Skill)
                        .map(|b| b.descriptor.context_cost().total_tokens())
                        .fold(instructions, u32::saturating_add);
                    if required > self.budget.max_instruction_tokens {
                        return Err(RuntimeError::config(format!(
                            "max_instruction_tokens budget {} requires {required} tokens",
                            self.budget.max_instruction_tokens
                        )));
                    }
                }
                Err(RuntimeError::config(format!(
                    "cannot activate `{}`: {reason:?}",
                    descriptor.id()
                )))
            }
        }
    }

    pub(super) fn authorize_and_materialize(
        &self,
        session: &SessionAbilities,
        plan: &crate::capability::ActivationPlan,
        active: &[RegistryId],
    ) -> Result<BTreeMap<RegistryId, Activated>, RuntimeError> {
        let plan_ids = plan
            .bindings
            .iter()
            .map(|binding| binding.descriptor.id().clone())
            .collect::<Vec<_>>();
        let satisfied = active
            .iter()
            .cloned()
            .chain(plan_ids.iter().cloned())
            .collect::<Vec<_>>();
        let mut materialized = BTreeMap::new();
        for binding in &plan.bindings {
            let descriptor = &binding.descriptor;
            let mut context = self
                .activation_context
                .clone()
                .with_active(active.iter().cloned())
                .with_satisfied(satisfied.iter().cloned());
            context.expected_revision = Some(descriptor.content_revision().clone());
            self.policy
                .authorize(descriptor, &context)
                .map_err(|error| RuntimeError::config(error.to_string()))?;
            let ability = session
                .scoped
                .resolve_ability(descriptor.id())
                .ok_or_else(|| {
                    RuntimeError::conflict(format!(
                        "selected ability `{}` is not available in the session scope",
                        descriptor.id()
                    ))
                })?;
            let payload = ability
                .materialize()
                .map_err(|error| RuntimeError::config(error.to_string()))?;
            match &payload {
                Activated::SkillInstructions(_) => {}
                Activated::ToolSchema(_) => {}
                _ => {
                    return Err(RuntimeError::config(format!(
                        "ability `{}` materialized a payload the direct harness cannot advertise",
                        descriptor.id()
                    )));
                }
            }
            materialized.insert(descriptor.id().clone(), payload);
        }
        Ok(materialized)
    }

    /// Resolve only a scoped, active tool. A staged or pending load is not
    /// callable until the provider has seen its result in a subsequent epoch.
    pub(crate) fn check_loaded_tool(
        &self,
        session: &SessionAbilities,
        name: &str,
    ) -> Result<(), &'static str> {
        let unavailable = "unknown or not authorized";
        let id = RegistryId::tool(name);
        let descriptor = session
            .descriptor_view
            .get(&id)
            .ok_or(unavailable)?
            .payload();
        let active = session.active_ids();
        if active.contains(&id) {
            // The current epoch was authorized on activation or restore.
            return Ok(());
        }
        // A scoped card alone is not proof of activation permission.
        let mut context = self
            .activation_context
            .clone()
            .with_active(active.iter().cloned())
            .with_satisfied(active);
        context.expected_revision = Some(descriptor.content_revision().clone());
        match self.policy.authorize(descriptor, &context) {
            Ok(())
            | Err(agent_runtime_ability::activation::ActivationError::DependencyUnsatisfied {
                ..
            }) => Err("tool is not loaded; load it first with registry.activate"),
            Err(_) => Err(unavailable),
        }
    }

    pub(crate) fn ensure_initial_activation(
        &self,
        session: &SessionAbilities,
        user_text: &str,
        emitter: &EventEmitter,
        turn: &Option<TurnId>,
    ) -> Result<(), RuntimeError> {
        let (already_active, initialized) = {
            let state = session.state.lock().expect("activation state poisoned");
            (
                state
                    .epochs
                    .current()
                    .map(|epoch| {
                        epoch
                            .activated()
                            .iter()
                            .map(|(id, _)| id.clone())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default(),
                state.initialized,
            )
        };
        if initialized {
            return Ok(());
        }

        let query = RoutingQuery::derive(user_text, session.routing_hints.clone());
        let (retrieval, plan) = self.select(
            &session.descriptor_view,
            &query,
            &already_active,
            self.budget.max_candidates,
        );
        emit_retrieval(emitter, turn, &retrieval);
        let materialized = self.authorize_and_materialize(session, &plan, &already_active)?;
        let mut state = session.state.lock().expect("activation state poisoned");
        if state.initialized {
            return Ok(());
        }
        state.materialized.extend(materialized);
        if !plan.bindings.is_empty() {
            let epoch = state.epochs.advance(plan.activated_ids()).clone();
            emit_activation_epoch(emitter, turn, &epoch);
        }
        state.initialized = true;
        Ok(())
    }
}
