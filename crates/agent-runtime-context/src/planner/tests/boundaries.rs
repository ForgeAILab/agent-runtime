use super::*;

#[test]
fn stable_and_no_cache_instructions_render_as_separate_blocks() {
    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(&p, &sizer, policy(100, 0));
    let plan = planner
        .plan(vec![
            text_fragment("tail", FragmentKind::DeveloperInstruction, "do not cache")
                .with_cache_class(CacheClass::NoCache),
            text_fragment("stable", FragmentKind::SystemInstruction, "stable policy"),
        ])
        .unwrap();

    assert_eq!(plan.messages().len(), 2);
    assert_eq!(plan.messages()[0].joined_text(), "stable policy");
    assert_eq!(plan.messages()[1].joined_text(), "do not cache");
    assert_eq!(
        plan.cache_boundary(),
        Some(ProviderCacheBoundary::new(0, 1, 0))
    );
    assert_eq!(
        plan.to_provider_request(ModelId::new("test-model"))
            .cache_boundary,
        plan.cache_boundary()
    );
}

#[test]
fn stable_history_boundary_excludes_an_ephemeral_tail() {
    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(&p, &sizer, policy(100, 0));
    let history = ContextFragment::new(
        "history",
        FragmentKind::History,
        FragmentSource::History,
        RegistryRevision::new("history-1"),
        FragmentContent::Message(Message::user("stable history")),
    );
    let tail = text_fragment("tail", FragmentKind::UserInput, "current input")
        .with_cache_class(CacheClass::Ephemeral);
    let plan = planner.plan(vec![tail, history]).unwrap();

    assert_eq!(plan.messages().len(), 2);
    assert_eq!(plan.messages()[0], Message::user("stable history"));
    assert_eq!(plan.messages()[1], Message::user("current input"));
    assert_eq!(
        plan.cache_boundary(),
        Some(ProviderCacheBoundary::new(0, 0, 1))
    );
}

#[test]
fn active_tool_loop_emits_rolling_ephemeral_boundary_ahead_of_tail_context() {
    let sizer = CharRatioSizer::default();
    let p = profile(128_000, 120_000, 4096);
    let planner = ContextPlanner::new(&p, &sizer, policy(100, 0));
    let sys = text_fragment("sys", FragmentKind::SystemInstruction, "stable policy");
    let input = text_fragment("history:0", FragmentKind::UserInput, "fix bug")
        .with_position(ContextPosition::new(ContextLane::Conversation, 0))
        .with_cache_class(CacheClass::Ephemeral);
    let assistant = ContextFragment::new(
        "history:1",
        FragmentKind::History,
        FragmentSource::History,
        RegistryRevision::new("1"),
        FragmentContent::Message(Message::text(
            agent_runtime_core::content::Role::Assistant,
            "checking",
        )),
    )
    .with_position(ContextPosition::new(ContextLane::Conversation, 1))
    .with_cache_class(CacheClass::Ephemeral);
    let tool_out = ContextFragment::new(
        "history:2",
        FragmentKind::ToolResult,
        FragmentSource::History,
        RegistryRevision::new("2"),
        FragmentContent::Message(Message::user("tool output")),
    )
    .with_position(ContextPosition::new(ContextLane::Conversation, 2))
    .with_cache_class(CacheClass::Ephemeral);
    let budget_notice = text_fragment("budget", FragmentKind::Continuation, "low budget")
        .with_position(ContextPosition::new(ContextLane::TailContext, 0))
        .with_cache_class(CacheClass::Ephemeral);
    let tail_message = ContextFragment::new(
        "tail:user",
        FragmentKind::Continuation,
        FragmentSource::Host,
        RegistryRevision::new("1"),
        FragmentContent::Message(Message::user("tail reminder")),
    )
    .with_position(ContextPosition::new(ContextLane::TailContext, 1))
    .with_cache_class(CacheClass::Ephemeral);

    let plan = planner
        .plan(vec![
            sys,
            input,
            assistant,
            tool_out,
            budget_notice,
            tail_message,
        ])
        .unwrap();

    assert_eq!(
        plan.cache_boundary(),
        Some(ProviderCacheBoundary::new(0, 1, 0).with_ephemeral_message_count(3))
    );
}

#[test]
fn a_later_changing_system_block_prevents_a_history_marker() {
    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(&p, &sizer, policy(100, 0));
    let history = ContextFragment::new(
        "history",
        FragmentKind::History,
        FragmentSource::History,
        RegistryRevision::new("history-1"),
        FragmentContent::Message(Message::user("stable history")),
    )
    .with_position(ContextPosition::new(ContextLane::Conversation, 0));
    let system_tail = text_fragment("system-tail", FragmentKind::Memory, "changing system")
        .with_position(ContextPosition::new(ContextLane::Conversation, 1))
        .with_cache_class(CacheClass::NoCache);
    let plan = planner.plan(vec![history, system_tail]).unwrap();

    assert_eq!(plan.messages().len(), 2);
    assert_eq!(
        plan.cache_boundary(),
        Some(ProviderCacheBoundary::default())
    );
}

fn history_message(index: u64, message: Message, class: CacheClass) -> ContextFragment {
    ContextFragment::new(
        format!("history:{index}"),
        FragmentKind::History,
        FragmentSource::History,
        RegistryRevision::new(format!("history-{index}")),
        FragmentContent::Message(message),
    )
    .with_position(ContextPosition::new(ContextLane::Conversation, index))
    .with_cache_class(class)
}

fn sealed_turn_with_input() -> Vec<ContextFragment> {
    vec![
        text_fragment("sys", FragmentKind::SystemInstruction, "stable policy"),
        history_message(0, Message::user("first question"), CacheClass::Stable),
        history_message(
            1,
            Message::text(Role::Assistant, "first answer"),
            CacheClass::Stable,
        ),
        history_message(2, Message::user("second question"), CacheClass::Ephemeral),
    ]
}

fn tail_note(body: &str) -> ContextFragment {
    text_fragment("budget", FragmentKind::Continuation, body)
        .with_position(ContextPosition::new(ContextLane::TailContext, 0))
        .with_cache_class(CacheClass::Ephemeral)
}

#[test]
fn an_in_place_trailing_note_keeps_the_history_boundary() {
    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let mut fragments = sealed_turn_with_input();
    fragments.push(tail_note("2,000 tokens left"));

    let hoisted = ContextPlanner::new(&p, &sizer, policy(100, 0))
        .plan(fragments.clone())
        .unwrap();
    assert_eq!(
        hoisted.cache_boundary(),
        Some(ProviderCacheBoundary::default()),
        "a hoisting adapter still moves the note ahead of sealed history"
    );

    let in_place = ContextPlanner::new(&p, &sizer, policy(100, 0))
        .with_trailing_system(TrailingSystemPlacement::InPlace)
        .plan(fragments)
        .unwrap();
    assert_eq!(
        in_place.cache_boundary(),
        Some(ProviderCacheBoundary::new(0, 1, 2))
    );
    let last = in_place.messages().last().unwrap();
    assert_eq!(last.role, Role::System);
    assert_eq!(last.joined_text(), "2,000 tokens left");
}

#[test]
fn an_in_place_note_keeps_the_rolling_marker_in_a_tool_loop() {
    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let mut fragments = sealed_turn_with_input();
    fragments.push(history_message(
        3,
        Message::text(Role::Assistant, "checking"),
        CacheClass::Ephemeral,
    ));
    fragments.push(history_message(
        4,
        Message::text(Role::Tool, "tool output"),
        CacheClass::Ephemeral,
    ));
    fragments.push(tail_note("plan: step 2 pending"));
    let plan = ContextPlanner::new(&p, &sizer, policy(100, 0))
        .with_trailing_system(TrailingSystemPlacement::InPlace)
        .plan(fragments)
        .unwrap();
    assert_eq!(
        plan.cache_boundary(),
        Some(ProviderCacheBoundary::new(0, 1, 2).with_ephemeral_message_count(5))
    );
}

#[test]
fn a_note_between_history_messages_is_in_place_too() {
    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let mut fragments = sealed_turn_with_input();
    // Sorts after the sealed answer and before the new input.
    fragments.insert(
        3,
        text_fragment("memory-note", FragmentKind::Memory, "changing note")
            .with_position(ContextPosition::new(ContextLane::Conversation, 1))
            .with_cache_class(CacheClass::NoCache),
    );
    let in_place = ContextPlanner::new(&p, &sizer, policy(100, 0))
        .with_trailing_system(TrailingSystemPlacement::InPlace)
        .plan(fragments.clone())
        .unwrap();
    assert_eq!(
        in_place.cache_boundary(),
        Some(ProviderCacheBoundary::new(0, 1, 2))
    );
    assert_eq!(in_place.messages()[3].role, Role::System);
    let hoisted = ContextPlanner::new(&p, &sizer, policy(100, 0))
        .plan(fragments)
        .unwrap();
    assert_eq!(
        hoisted.cache_boundary(),
        Some(ProviderCacheBoundary::default())
    );
}

#[test]
fn a_changing_memory_lane_block_is_unaffected_by_in_place_placement() {
    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let mut fragments = sealed_turn_with_input();
    // The Memory lane sorts ahead of the conversation, so even an
    // in-place adapter puts it before history: no history is stable.
    fragments.push(
        text_fragment("memory", FragmentKind::Memory, "changing memory")
            .with_cache_class(CacheClass::NoCache),
    );
    let plan = |placement| {
        ContextPlanner::new(&p, &sizer, policy(100, 0))
            .with_trailing_system(placement)
            .plan(fragments.clone())
            .unwrap()
    };
    let in_place = plan(TrailingSystemPlacement::InPlace);
    assert_eq!(in_place.messages()[1].role, Role::System);
    let boundary = in_place.cache_boundary().unwrap();
    assert_eq!(boundary.stable_message_count, 0);
    assert_eq!(
        in_place.cache_boundary(),
        plan(TrailingSystemPlacement::Hoisted).cache_boundary()
    );
}

#[test]
fn a_sealed_note_before_its_response_keeps_the_history_boundary() {
    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let note = |id: &str, sequence: u64, priority: i32, class: CacheClass| {
        text_fragment(id, FragmentKind::Continuation, "2,000 tokens left")
            .with_position(ContextPosition::new(ContextLane::Conversation, sequence))
            .with_priority(priority)
            .with_cache_class(class)
    };
    let fragments = vec![
        text_fragment("sys", FragmentKind::SystemInstruction, "stable policy"),
        history_message(0, Message::user("question"), CacheClass::Stable),
        note("sent-note:1:0", 0, 1, CacheClass::Stable),
        history_message(
            1,
            Message::text(Role::Assistant, "answer"),
            CacheClass::Stable,
        ),
        history_message(2, Message::user("next question"), CacheClass::Ephemeral),
    ];
    let plan = ContextPlanner::new(&p, &sizer, policy(100, 0))
        .with_trailing_system(TrailingSystemPlacement::InPlace)
        .plan(fragments)
        .unwrap();
    assert_eq!(
        plan.cache_boundary(),
        Some(ProviderCacheBoundary::new(0, 1, 2)),
        "the note is not a system block and the sealed answer still marks"
    );
    let roles: Vec<Role> = plan.messages().iter().map(|m| m.role).collect();
    assert_eq!(
        roles,
        vec![
            Role::System,
            Role::User,
            Role::System,
            Role::Assistant,
            Role::User
        ]
    );
}

#[test]
fn closing_notes_are_the_tail_system_run_after_the_conversation() {
    let mut fragments = sealed_turn_with_input();
    fragments.push(tail_note("2,000 tokens left"));
    fragments.push(
        text_fragment("plan", FragmentKind::Continuation, "plan: step 2")
            .with_position(ContextPosition::new(ContextLane::TailContext, 1)),
    );
    let ids: Vec<&str> = closing_notes(&fragments)
        .iter()
        .map(|fragment| fragment.id.as_str())
        .collect();
    assert_eq!(ids, vec!["budget", "plan"]);

    let mut steered = sealed_turn_with_input();
    steered.push(tail_note("2,000 tokens left"));
    steered.push(
        ContextFragment::new(
            "tail:user",
            FragmentKind::Continuation,
            FragmentSource::Host,
            RegistryRevision::new("1"),
            FragmentContent::Message(Message::user("tail reminder")),
        )
        .with_position(ContextPosition::new(ContextLane::TailContext, 1)),
    );
    assert!(
        closing_notes(&steered).is_empty(),
        "a user message closes it"
    );
    assert!(closing_notes(&[tail_note("alone")]).is_empty());

    // A system message from history in the same run: no partial copy.
    let mut mixed = sealed_turn_with_input();
    mixed.push(history_message(
        3,
        Message::system("history note"),
        CacheClass::NoCache,
    ));
    mixed.push(tail_note("2,000 tokens left"));
    assert!(closing_notes(&mixed).is_empty());
}

#[test]
fn a_note_after_an_assistant_message_is_in_place_too() {
    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let fragments = vec![
        text_fragment("sys", FragmentKind::SystemInstruction, "stable policy"),
        history_message(0, Message::user("question"), CacheClass::Stable),
        history_message(
            1,
            Message::text(Role::Assistant, "answer"),
            CacheClass::Stable,
        ),
        tail_note("continue the goal"),
    ];
    let plan = ContextPlanner::new(&p, &sizer, policy(100, 0))
        .with_trailing_system(TrailingSystemPlacement::InPlace)
        .plan(fragments.clone())
        .unwrap();
    assert_eq!(
        plan.cache_boundary(),
        Some(ProviderCacheBoundary::new(0, 1, 2))
    );
    let hoisted = ContextPlanner::new(&p, &sizer, policy(100, 0))
        .plan(fragments)
        .unwrap();
    assert_eq!(
        hoisted.cache_boundary(),
        Some(ProviderCacheBoundary::default())
    );
}

#[test]
fn changing_instructions_still_clear_an_in_place_boundary() {
    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let mut fragments = sealed_turn_with_input();
    fragments.push(
        // Instruction text always merges into the leading system block,
        // whatever its position, so it moves ahead of sealed history.
        text_fragment("dev", FragmentKind::DeveloperInstruction, "changing rule")
            .with_position(ContextPosition::new(ContextLane::TailContext, 1))
            .with_cache_class(CacheClass::NoCache),
    );
    fragments.push(tail_note("2,000 tokens left"));
    let plan = ContextPlanner::new(&p, &sizer, policy(100, 0))
        .with_trailing_system(TrailingSystemPlacement::InPlace)
        .plan(fragments)
        .unwrap();
    assert_eq!(
        plan.cache_boundary(),
        Some(ProviderCacheBoundary::default())
    );
}

#[test]
fn a_stable_in_place_note_fails_closed() {
    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let fragments = vec![
        text_fragment("sys", FragmentKind::SystemInstruction, "stable policy"),
        history_message(0, Message::user("question"), CacheClass::Stable),
        text_fragment("note", FragmentKind::Continuation, "stable note")
            .with_position(ContextPosition::new(ContextLane::TailContext, 0)),
    ];
    let plan = ContextPlanner::new(&p, &sizer, policy(100, 0))
        .with_trailing_system(TrailingSystemPlacement::InPlace)
        .plan(fragments)
        .unwrap();
    assert_eq!(
        plan.cache_boundary(),
        Some(ProviderCacheBoundary::default())
    );
}

#[test]
fn the_cache_contract_selects_in_place_placement() {
    use crate::cache::ProviderCacheCapability;
    use agent_runtime_core::provider::{CacheEvidenceCapabilities, ProviderCacheContract};

    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let mut fragments = sealed_turn_with_input();
    fragments.push(tail_note("2,000 tokens left"));
    let capability = ProviderCacheCapability::from_contract(
        RegistryRevision::new("cache-1"),
        "test-provider",
        ProviderCacheContract {
            behavior: ProviderCacheBehavior::ExplicitBreakpoint { max_breakpoints: 4 },
            evidence: CacheEvidenceCapabilities {
                stream: true,
                ..Default::default()
            },
            trailing_system: TrailingSystemPlacement::InPlace,
            ..ProviderCacheContract::default()
        },
    );
    let plan = ContextPlanner::new(&p, &sizer, policy(100, 0))
        .with_cache_endpoint_identity(CacheEndpointIdentity::from_opaque(
            b"endpoint",
            RegistryRevision::new("endpoint-1"),
        ))
        .plan_with_cache(fragments, None, &capability, None)
        .unwrap();
    assert_eq!(
        plan.cache_boundary(),
        Some(ProviderCacheBoundary::new(0, 1, 2))
    );
    assert!(plan.cache_plan().unwrap().cache_identity().is_some());
}

#[test]
fn stable_tools_and_system_use_the_system_lane_as_the_last_boundary() {
    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(&p, &sizer, policy(100, 0));
    let tool = ToolSchema {
        name: "search".into(),
        description: "search".into(),
        input_schema: serde_json::json!({"type": "object"}),
    };
    let plan = planner
        .plan(vec![
            ContextFragment::new(
                "tool",
                FragmentKind::ToolSchema,
                FragmentSource::Host,
                RegistryRevision::new("tool-1"),
                FragmentContent::Tool(Box::new(tool.clone())),
            ),
            text_fragment("system", FragmentKind::SystemInstruction, "stable system"),
        ])
        .unwrap();

    assert_eq!(plan.tools(), &[tool]);
    assert_eq!(plan.messages().len(), 1);
    assert_eq!(
        plan.cache_boundary(),
        Some(ProviderCacheBoundary::new(1, 1, 0))
    );
}

#[test]
fn changing_tool_forces_later_lanes_closed_and_stays_out_of_identity() {
    use crate::cache::ProviderCacheCapability;

    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(&p, &sizer, policy(100, 0)).with_cache_endpoint_identity(
        CacheEndpointIdentity::from_opaque("test-endpoint", RegistryRevision::new("endpoint-1")),
    );
    let capability =
        ProviderCacheCapability::full(RegistryRevision::new("cache-1"), "test-provider");
    let fragments = |changing_description: &str| {
        vec![
            ContextFragment::new(
                "a-stable-tool",
                FragmentKind::ToolSchema,
                FragmentSource::Host,
                RegistryRevision::new("tool-1"),
                FragmentContent::Tool(Box::new(ToolSchema {
                    name: "stable".into(),
                    description: "stable schema".into(),
                    input_schema: serde_json::json!({"type": "object"}),
                })),
            ),
            ContextFragment::new(
                "z-changing-tool",
                FragmentKind::ToolSchema,
                FragmentSource::Host,
                RegistryRevision::new("tool-1"),
                FragmentContent::Tool(Box::new(ToolSchema {
                    name: "changing".into(),
                    description: changing_description.into(),
                    input_schema: serde_json::json!({"type": "object"}),
                })),
            )
            .with_cache_class(CacheClass::NoCache),
            text_fragment("system", FragmentKind::SystemInstruction, "stable system"),
        ]
    };

    let first = planner
        .plan_with_cache(fragments("tail-a"), None, &capability, None)
        .unwrap();
    let representable = vec![
        ContextFragment::new(
            "a-stable-tool",
            FragmentKind::ToolSchema,
            FragmentSource::Host,
            RegistryRevision::new("tool-1"),
            FragmentContent::Tool(Box::new(ToolSchema {
                name: "stable".into(),
                description: "stable schema".into(),
                input_schema: serde_json::json!({"type": "object"}),
            })),
        ),
        text_fragment("system", FragmentKind::SystemInstruction, "stable system"),
    ];
    let second = planner
        .plan_with_cache(representable.clone(), None, &capability, first.cache_plan())
        .unwrap();

    assert_eq!(
        first.cache_boundary(),
        Some(ProviderCacheBoundary::default())
    );
    assert_eq!(first.cache_plan().unwrap().expected_read_tokens(), None);
    assert!(
        first
            .cache_plan()
            .unwrap()
            .first_changed_fragment()
            .is_none()
    );
    assert!(
        second
            .cache_plan()
            .unwrap()
            .first_changed_fragment()
            .is_none()
    );
    assert_eq!(
        second.cache_plan().unwrap().expected_read_tokens(),
        None,
        "an unmarked request must not seed the next provider expectation"
    );
    let third = planner
        .plan_with_cache(representable, None, &capability, second.cache_plan())
        .unwrap();
    assert_eq!(
        third.cache_plan().unwrap().expected_read_tokens(),
        Some(u64::from(
            third.cache_plan().unwrap().preserved_prefix_tokens
        )),
        "the representable request establishes the next baseline only after it is itself a predecessor"
    );
}

#[test]
fn implicit_provider_all_zero_boundary_cannot_seed_a_later_expectation() {
    use crate::cache::ProviderCacheCapability;

    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(&p, &sizer, policy(100, 0)).with_cache_endpoint_identity(
        CacheEndpointIdentity::from_opaque("test-endpoint", RegistryRevision::new("endpoint-1")),
    );
    let capability = ProviderCacheCapability::from_control(
        RegistryRevision::new("cache-implicit-1"),
        "test-provider",
        PromptCacheControl::Implicit,
    );
    let unmarked = || {
        vec![
            ContextFragment::new(
                "a-stable-tool",
                FragmentKind::ToolSchema,
                FragmentSource::Host,
                RegistryRevision::new("tool-1"),
                FragmentContent::Tool(Box::new(ToolSchema {
                    name: "stable".into(),
                    description: "stable schema".into(),
                    input_schema: serde_json::json!({"type": "object"}),
                })),
            ),
            ContextFragment::new(
                "z-changing-tool",
                FragmentKind::ToolSchema,
                FragmentSource::Host,
                RegistryRevision::new("tool-1"),
                FragmentContent::Tool(Box::new(ToolSchema {
                    name: "changing".into(),
                    description: "changing schema".into(),
                    input_schema: serde_json::json!({"type": "object"}),
                })),
            )
            .with_cache_class(CacheClass::NoCache),
            text_fragment("system", FragmentKind::SystemInstruction, "stable system"),
        ]
    };
    let representable = || {
        vec![
            ContextFragment::new(
                "a-stable-tool",
                FragmentKind::ToolSchema,
                FragmentSource::Host,
                RegistryRevision::new("tool-1"),
                FragmentContent::Tool(Box::new(ToolSchema {
                    name: "stable".into(),
                    description: "stable schema".into(),
                    input_schema: serde_json::json!({"type": "object"}),
                })),
            ),
            text_fragment("system", FragmentKind::SystemInstruction, "stable system"),
        ]
    };

    let first = planner
        .plan_with_cache(unmarked(), None, &capability, None)
        .unwrap();
    assert_eq!(
        first.cache_boundary(),
        Some(ProviderCacheBoundary::default())
    );
    let first_cache = first.cache_plan().expect("first cache plan");
    assert_eq!(first_cache.expected_read_tokens(), None);
    assert!(!first_cache.provider_baseline_available);
    assert!(
        first_cache.cache_identity().is_none(),
        "an authoritative all-zero boundary must suppress implicit provider identity"
    );

    let second = planner
        .plan_with_cache(representable(), None, &capability, first.cache_plan())
        .unwrap();
    let second_cache = second.cache_plan().expect("second cache plan");
    assert!(second_cache.provider_baseline_available);
    assert_eq!(
        second_cache.expected_read_tokens(),
        None,
        "the unmarked implicit request must not seed B's provider expectation"
    );

    let third = planner
        .plan_with_cache(representable(), None, &capability, second.cache_plan())
        .unwrap();
    let third_cache = third.cache_plan().expect("third cache plan");
    assert_eq!(
        third_cache.expected_read_tokens(),
        Some(u64::from(third_cache.preserved_prefix_tokens)),
        "only the representable B request can seed C's expectation"
    );
}

#[test]
fn stable_history_projection_uses_fragment_kind_not_id_prefix() {
    use crate::cache::ProviderCacheCapability;

    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(&p, &sizer, policy(100, 0)).with_cache_endpoint_identity(
        CacheEndpointIdentity::from_opaque("test-endpoint", RegistryRevision::new("endpoint-1")),
    );
    let capability =
        ProviderCacheCapability::full(RegistryRevision::new("cache-1"), "test-provider");
    let plan = planner
        .plan_with_cache(
            vec![
                text_fragment("memo", FragmentKind::History, "committed"),
                text_fragment("history:misclassified", FragmentKind::Memory, "memory"),
            ],
            None,
            &capability,
            None,
        )
        .unwrap();
    let identity = plan
        .cache_plan()
        .and_then(|cache| cache.cache_identity())
        .expect("exact cache identity");
    let wire = serde_json::to_value(identity).expect("identity serializes");
    let history = wire["stable_history"].as_array().expect("history array");
    assert_eq!(history.len(), 1);
    assert_eq!(history[0]["id"], "memo");
}
