use super::*;
use std::collections::BTreeMap as StdBTreeMap;

use agent_runtime_core::catalog::{Modality, ModelLimits, ResolvedModelProfile};
use agent_runtime_core::content::{ContentPart, Message, Role, ToolCall, ToolResultBlock};
use agent_runtime_core::provider::{
    CacheEndpointIdentity, Capabilities, ModelId, PromptCacheControl, ProviderCacheBehavior,
    ProviderCacheBoundary, ToolSchema,
};
use agent_runtime_registry::{Fingerprint, RegistryRevision};

use crate::budget::ContextErrorKind;
use crate::fragment::{CacheClass, ContextLane, ContextPosition, FragmentSource};
use crate::sizing::CharRatioSizer;

fn profile(
    context_tokens: u32,
    max_input_tokens: u32,
    max_output_tokens: u32,
) -> ResolvedModelProfile {
    ResolvedModelProfile {
        provider: "test".to_owned(),
        model: ModelId::new("test-model"),
        aliases: Vec::new(),
        limits: ModelLimits::new(context_tokens, max_input_tokens, max_output_tokens),
        input_modalities: vec![Modality::Text],
        output_modalities: vec![Modality::Text],
        capabilities: Capabilities::basic_streaming(),
        tokenizer: None,
        request_adapter: None,
        cache_policy: None,
        provenance: StdBTreeMap::new(),
    }
}

fn policy(output_reserve: u32, reasoning_reserve: u32) -> ContextPolicy {
    ContextPolicy::new(
        RegistryRevision::new("policy-1"),
        output_reserve,
        reasoning_reserve,
    )
}

fn text_fragment(id: &str, kind: FragmentKind, body: &str) -> ContextFragment {
    ContextFragment::new(
        id,
        kind,
        FragmentSource::Host,
        RegistryRevision::from_content(body),
        FragmentContent::Text(body.to_owned()),
    )
}

fn image_part(index: usize) -> ContentPart {
    ContentPart::Image {
        url: format!("https://example.com/image-{index}.png"),
        detail: Some("high".into()),
    }
}

fn image_history(count: usize) -> Vec<ContextFragment> {
    (0..count)
        .map(|index| {
            ContextFragment::new(
                format!("history:{index}"),
                FragmentKind::History,
                FragmentSource::History,
                RegistryRevision::new("image-1"),
                FragmentContent::Message(Message::assistant(vec![image_part(index)])),
            )
            .with_position(ContextPosition::new(
                ContextLane::Conversation,
                index as u64,
            ))
        })
        .collect()
}

fn inline_image_count(plan: &ContextPlan) -> usize {
    fn count(parts: &[ContentPart]) -> usize {
        parts
            .iter()
            .map(|part| match part {
                ContentPart::Image { .. } => 1,
                ContentPart::ToolResult(result) => count(&result.content),
                _ => 0,
            })
            .sum()
    }
    plan.messages()
        .iter()
        .map(|message| count(&message.content))
        .sum()
}

#[test]
fn text_only_tool_image_is_projected_before_sizing_and_cache_identity() {
    let p = profile(300, 300, 50);
    let sizer = CharRatioSizer::default().with_image_tokens(10_000);
    let endpoint = CacheEndpointIdentity::from_opaque(b"test-endpoint", RegistryRevision::new("1"));
    let planner =
        ContextPlanner::new(&p, &sizer, policy(50, 0)).with_cache_endpoint_identity(endpoint);
    let call_id = ToolCallId::new("screenshot-call");
    let call = ContextFragment::new(
        "call",
        FragmentKind::History,
        FragmentSource::History,
        RegistryRevision::new("1"),
        FragmentContent::Message(Message::assistant(vec![ContentPart::ToolCall(ToolCall {
            id: call_id.clone(),
            name: "screenshot".into(),
            arguments: serde_json::json!({}),
        })])),
    )
    .paired_with(call_id.clone())
    .with_position(ContextPosition::new(ContextLane::Conversation, 0));
    let result = ContextFragment::new(
        "result",
        FragmentKind::ToolResult,
        FragmentSource::Tool,
        RegistryRevision::new("1"),
        FragmentContent::Message(Message::tool_result(ToolResultBlock {
            call_id: call_id.clone(),
            name: "screenshot".into(),
            content: vec![image_part(0)],
            is_error: false,
        })),
    )
    .paired_with(call_id)
    .with_position(ContextPosition::new(ContextLane::Conversation, 1))
    .with_token_hint(10_000);
    let canonical = vec![call, result];
    let original = canonical.clone();
    let capability = ProviderCacheCapability::full(RegistryRevision::new("cache-1"), "test");
    let plan = planner
        .plan_with_cache(canonical.clone(), None, &capability, None)
        .unwrap();
    assert_eq!(inline_image_count(&plan), 0);
    assert_eq!(
        plan.image_projection_report(),
        &ImageProjectionReport {
            text_only: 1,
            window: 0
        }
    );
    assert!(plan.input_tokens() < 250);
    assert_eq!(canonical, original);
    assert_eq!(plan.cache_boundary().unwrap().stable_message_count, 2);
    assert_ne!(plan.segments()[1].content_hash, canonical[1].content_hash());
    let mut projected = canonical;
    project_fragments(&mut projected, false, None);
    let expected = planner
        .plan_with_cache(projected, None, &capability, None)
        .unwrap();
    assert_eq!(plan.segments(), expected.segments());
    assert_eq!(
        plan.cache_plan().unwrap().cache_identity(),
        expected.cache_plan().unwrap().cache_identity()
    );
}

#[test]
fn image_window_keeps_the_prefix_stable_between_advances() {
    let mut p = profile(100_000, 100_000, 100);
    p.input_modalities.push(Modality::Image);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(
        &p,
        &sizer,
        policy(100, 0).with_image_window(crate::ImageWindow::new(10)),
    );
    let first = planner.plan(image_history(14)).unwrap();
    let second = planner.plan(image_history(15)).unwrap();
    assert_eq!(inline_image_count(&first), 14);
    assert_eq!(inline_image_count(&second), 15);
    assert_eq!(first.messages(), &second.messages()[..14]);
    assert_eq!(first.segments(), &second.segments()[..14]);
    assert_eq!(
        second.image_projection_report(),
        &ImageProjectionReport::default()
    );
}

#[test]
fn image_window_replays_every_prefix_between_high_marks() {
    let mut p = profile(100_000, 100_000, 100);
    p.input_modalities.push(Modality::Image);
    let sizer = CharRatioSizer::default();
    let window = crate::ImageWindow {
        high: Some(7),
        ..crate::ImageWindow::new(2)
    };
    let build = || ContextPlanner::new(&p, &sizer, policy(100, 0).with_image_window(window));
    let planner = build();
    let mut previous = planner.plan(vec![]).unwrap();
    for n in 1..=17 {
        let plan = planner.plan(image_history(n)).unwrap();
        let omitted = match n {
            1..=6 => 0,
            7..=11 => 5,
            12..=16 => 10,
            _ => 15,
        };
        assert_eq!(plan.image_projection_report().window, omitted, "image {n}");
        assert_eq!(inline_image_count(&plan), n - omitted as usize);
        if previous.image_projection_report().window == omitted {
            assert_eq!(previous.messages(), &plan.messages()[..n - 1]);
            assert_eq!(previous.segments(), &plan.segments()[..n - 1]);
        }
        assert_eq!(plan, build().plan(image_history(n)).unwrap());
        assert_eq!(plan, planner.plan(image_history(n)).unwrap());
        previous = plan;
    }
}

#[test]
fn image_window_marks_change_revisions_even_before_the_first_move() {
    let mut p = profile(100_000, 100_000, 100);
    p.input_modalities.push(Modality::Image);
    let sizer = CharRatioSizer::default();
    let capability = ProviderCacheCapability::full(RegistryRevision::new("1"), "test");
    let plan = |settings| {
        let window = serde_json::from_str(settings).unwrap();
        let planner = ContextPlanner::new(&p, &sizer, policy(100, 0).with_image_window(window));
        let plain = planner.plan(image_history(1)).unwrap();
        let cached = planner
            .plan_with_cache_and_revisions(
                image_history(1),
                None,
                &capability,
                None,
                PlanInputs::new().with("host", "1"),
            )
            .unwrap();
        assert_eq!(
            cached.plan_inputs(),
            &plain.plan_inputs().clone().with("host", "1")
        );
        plain
    };
    let legacy = plan(r#"{"inline":2}"#);
    assert_eq!(
        legacy.plan_inputs(),
        &PlanInputs::new().with("image_window", "2")
    );
    let high = plan(r#"{"inline":2,"high":7}"#);
    let bounded = plan(r#"{"inline":2,"high":7,"max_bytes":100}"#);
    assert_ne!(legacy.fingerprint(), high.fingerprint());
    assert_ne!(high.fingerprint(), bounded.fingerprint());
    assert_eq!(
        bounded.plan_inputs(),
        &PlanInputs::new().with("image_window", "2,high=7,max_bytes=100")
    );
}

#[test]
fn image_window_advances_by_a_whole_step() {
    let mut p = profile(100_000, 100_000, 100);
    p.input_modalities.push(Modality::Image);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(
        &p,
        &sizer,
        policy(100, 0).with_image_window(crate::ImageWindow::new(10)),
    );
    let canonical = image_history(20);
    let plan = planner.plan(canonical.clone()).unwrap();
    assert_eq!(inline_image_count(&plan), 10);
    assert_eq!(
        plan.image_projection_report(),
        &ImageProjectionReport {
            text_only: 0,
            window: 10
        }
    );
    for (index, message) in plan.messages().iter().enumerate() {
        assert_eq!(
            matches!(message.content[0], ContentPart::Image { .. }),
            index >= 10
        );
        if index < 10 {
            assert!(
                message.content[0]
                    .as_text()
                    .unwrap()
                    .contains("not included in this request")
            );
        }
    }
    assert_eq!(plan, planner.plan(canonical).unwrap());
}

#[test]
fn newest_user_images_are_exempt_and_not_counted() {
    let mut p = profile(100_000, 100_000, 100);
    p.input_modalities.push(Modality::Image);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(
        &p,
        &sizer,
        policy(100, 0).with_image_window(crate::ImageWindow::new(3)),
    );
    let mut fragments = image_history(5);
    fragments.push(
        ContextFragment::new(
            "user",
            FragmentKind::UserInput,
            FragmentSource::Host,
            RegistryRevision::new("1"),
            FragmentContent::Message(Message {
                role: Role::User,
                content: (0..6).map(image_part).collect(),
            }),
        )
        .with_position(ContextPosition::new(ContextLane::Conversation, 5)),
    );
    let plan = planner.plan(fragments).unwrap();
    assert_eq!(inline_image_count(&plan), 11);
    assert_eq!(plan.messages()[5].content.len(), 6);
    assert_eq!(
        plan.image_projection_report(),
        &ImageProjectionReport::default()
    );
}

#[test]
fn text_user_input_ends_the_previous_user_image_exemption_and_zero_means_one() {
    let mut p = profile(100_000, 100_000, 100);
    p.input_modalities.push(Modality::Image);
    let sizer = CharRatioSizer::default();
    let mut fragments = image_history(2);
    let FragmentContent::Message(message) = &mut fragments[0].content else {
        panic!("expected message")
    };
    message.role = Role::User;
    fragments.push(
        text_fragment("current", FragmentKind::UserInput, "next question")
            .with_position(ContextPosition::new(ContextLane::Conversation, 2)),
    );
    let zero = ContextPlanner::new(
        &p,
        &sizer,
        policy(100, 0).with_image_window(crate::ImageWindow::new(0)),
    )
    .plan(fragments.clone())
    .unwrap();
    let one = ContextPlanner::new(
        &p,
        &sizer,
        policy(100, 0).with_image_window(crate::ImageWindow::new(1)),
    )
    .plan(fragments)
    .unwrap();
    assert_eq!(zero, one);
    assert_eq!(zero.image_projection_report().window, 1);
    assert!(zero.messages()[0].content[0].as_text().is_some());
}

#[test]
fn unset_image_window_preserves_messages_and_legacy_fingerprint() {
    let mut p = profile(100_000, 100_000, 100);
    p.input_modalities.push(Modality::Image);
    let sizer = CharRatioSizer::default();
    let fragments = image_history(2);
    let planner = ContextPlanner::new(&p, &sizer, policy(100, 0));
    let plan = planner.plan(fragments.clone()).unwrap();
    let (messages, _) = merge_into_messages(&fragments, TrailingSystemPlacement::Hoisted);
    let legacy = ContextPlan::new(
        messages.clone(),
        Vec::new(),
        plan.segments().to_vec(),
        BudgetReport::compute(&fragments, &sizer, planner.budget()),
        p.fingerprint(),
    );
    assert_eq!(plan.messages(), messages);
    assert_eq!(plan.fingerprint(), legacy.fingerprint());
    assert_eq!(inline_image_count(&plan), 2);
    let configured = ContextPlanner::new(
        &p,
        &sizer,
        policy(100, 0).with_image_window(crate::ImageWindow::new(10)),
    )
    .plan(fragments.clone())
    .unwrap();
    assert_eq!(plan.messages(), configured.messages());
    assert_ne!(plan.fingerprint(), configured.fingerprint());
    let capability = ProviderCacheCapability::full(RegistryRevision::new("cache-1"), "test");
    let cached = ContextPlanner::new(
        &p,
        &sizer,
        policy(100, 0).with_image_window(crate::ImageWindow::new(10)),
    )
    .plan_with_cache_and_revisions(
        fragments,
        None,
        &capability,
        None,
        PlanInputs::new().with("host", "1"),
    )
    .unwrap();
    assert!(
        cached
            .plan_inputs()
            .revisions()
            .any(|(name, value)| name == "image_window" && value == "10")
    );
    assert!(
        cached
            .plan_inputs()
            .revisions()
            .any(|(name, value)| name == "host" && value == "1")
    );
}

#[test]
fn fragments_are_sorted_canonically_regardless_of_contribution_order() {
    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(&p, &sizer, policy(100, 0));

    let fragments = vec![
        text_fragment("input", FragmentKind::UserInput, "hi"),
        text_fragment("sys", FragmentKind::SystemInstruction, "be helpful"),
        text_fragment("dev", FragmentKind::DeveloperInstruction, "be terse"),
    ];
    let plan = planner.plan(fragments).unwrap();
    let ids: Vec<&str> = plan
        .segments()
        .iter()
        .map(|s| s.fragment.as_str())
        .collect();
    assert_eq!(ids, ["sys", "dev", "input"]);

    let reordered = vec![
        text_fragment("input", FragmentKind::UserInput, "hi"),
        text_fragment("dev", FragmentKind::DeveloperInstruction, "be terse"),
        text_fragment("sys", FragmentKind::SystemInstruction, "be helpful"),
    ];
    let plan2 = planner.plan(reordered).unwrap();
    let ids2: Vec<&str> = plan2
        .segments()
        .iter()
        .map(|s| s.fragment.as_str())
        .collect();
    assert_eq!(ids2, ids);
}

#[test]
fn same_fragments_in_any_contribution_order_produce_the_same_plan_fingerprint() {
    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(&p, &sizer, policy(100, 0));

    let a = vec![
        text_fragment("sys", FragmentKind::SystemInstruction, "be helpful"),
        text_fragment("input", FragmentKind::UserInput, "hi"),
    ];
    let b = vec![
        text_fragment("input", FragmentKind::UserInput, "hi"),
        text_fragment("sys", FragmentKind::SystemInstruction, "be helpful"),
    ];
    let plan_a = planner.plan(a).unwrap();
    let plan_b = planner.plan(b).unwrap();
    assert_eq!(plan_a.fingerprint(), plan_b.fingerprint());
}

#[test]
fn duplicate_fragment_ids_fail_before_sorting_or_accounting() {
    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(&p, &sizer, policy(100, 0));

    let error = planner
        .plan(vec![
            text_fragment("same", FragmentKind::SystemInstruction, "first"),
            text_fragment("same", FragmentKind::Memory, "second"),
        ])
        .unwrap_err();
    assert_eq!(error.kind, ContextErrorKind::DuplicateFragmentId);
    assert!(error.message.contains("same"));
}

#[test]
fn an_unmatched_tool_call_is_rejected_as_invalid_pairing() {
    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(&p, &sizer, policy(100, 0));

    let call_id = ToolCallId::new("call-1");
    let call_message = Message::assistant(vec![ContentPart::ToolCall(ToolCall {
        id: call_id.clone(),
        name: "search".into(),
        arguments: serde_json::json!({}),
    })]);
    let call_fragment = ContextFragment::new(
        "call",
        FragmentKind::History,
        FragmentSource::History,
        RegistryRevision::new("h1"),
        FragmentContent::Message(call_message),
    )
    .paired_with(call_id.clone());

    let fragments = vec![
        text_fragment("sys", FragmentKind::SystemInstruction, "be helpful"),
        call_fragment,
    ];
    let err = planner.plan(fragments).unwrap_err();
    assert_eq!(err.kind, ContextErrorKind::InvalidPairing);
    assert_eq!(err.call, Some(call_id));
}

#[test]
fn a_matched_tool_call_and_result_pair_plans_successfully() {
    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(&p, &sizer, policy(100, 0));

    let call_id = ToolCallId::new("call-1");
    let call_message = Message::assistant(vec![ContentPart::ToolCall(ToolCall {
        id: call_id.clone(),
        name: "search".into(),
        arguments: serde_json::json!({"q": "rust"}),
    })]);
    let call_fragment = ContextFragment::new(
        "call",
        FragmentKind::History,
        FragmentSource::History,
        RegistryRevision::new("h1"),
        FragmentContent::Message(call_message),
    )
    .paired_with(call_id.clone());

    let result_message = Message::tool_result(ToolResultBlock {
        call_id: call_id.clone(),
        name: "search".into(),
        content: vec![ContentPart::text("done")],
        is_error: false,
    });
    let result_fragment = ContextFragment::new(
        "result",
        FragmentKind::ToolResult,
        FragmentSource::Tool,
        RegistryRevision::new("r1"),
        FragmentContent::Message(result_message),
    )
    .paired_with(call_id);

    let fragments = vec![
        text_fragment("sys", FragmentKind::SystemInstruction, "be helpful"),
        call_fragment,
        result_fragment,
    ];
    let plan = planner.plan(fragments).unwrap();
    assert_eq!(plan.messages().len(), 3);
}

#[test]
fn instruction_fragments_merge_into_one_system_message() {
    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(&p, &sizer, policy(100, 0));
    let fragments = vec![
        text_fragment("sys", FragmentKind::SystemInstruction, "be helpful"),
        text_fragment("dev", FragmentKind::DeveloperInstruction, "be terse"),
        text_fragment(
            "ability",
            FragmentKind::AbilityInstruction,
            "use the search tool",
        ),
        text_fragment("input", FragmentKind::UserInput, "hi"),
    ];
    let plan = planner.plan(fragments).unwrap();
    assert_eq!(plan.messages().len(), 2);
    assert_eq!(plan.messages()[0].role, Role::System);
    let joined = plan.messages()[0].joined_text();
    assert!(joined.contains("be helpful"));
    assert!(joined.contains("be terse"));
    assert!(joined.contains("use the search tool"));
}

mod boundaries;

#[test]
fn tool_schema_does_not_hide_a_later_ability_instruction() {
    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(&p, &sizer, policy(100, 0));
    let schema = ToolSchema {
        name: "search".into(),
        description: "searches".into(),
        input_schema: serde_json::json!({"type": "object"}),
    };
    let fragments = vec![
        text_fragment("sys", FragmentKind::SystemInstruction, "be helpful"),
        ContextFragment::new(
            "tool",
            FragmentKind::ToolSchema,
            FragmentSource::Host,
            RegistryRevision::new("t1"),
            FragmentContent::Tool(Box::new(schema)),
        )
        .with_position(ContextPosition::new(ContextLane::Capabilities, 1)),
        text_fragment(
            "late-ability",
            FragmentKind::AbilityInstruction,
            "follow the activated skill",
        )
        .with_position(ContextPosition::new(ContextLane::Capabilities, 10)),
        text_fragment("input", FragmentKind::UserInput, "hi"),
    ];

    let plan = planner.plan(fragments).unwrap();
    assert_eq!(plan.messages()[0].role, Role::System);
    let instructions = plan.messages()[0].joined_text();
    assert!(instructions.contains("be helpful"));
    assert!(instructions.contains("follow the activated skill"));
    assert_eq!(plan.messages()[1], Message::user("hi"));
}

#[test]
fn tool_fragments_are_collected_into_the_tool_list() {
    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(&p, &sizer, policy(100, 0));
    let schema = ToolSchema {
        name: "search".into(),
        description: "searches".into(),
        input_schema: serde_json::json!({"type": "object"}),
    };
    let fragments = vec![
        text_fragment("sys", FragmentKind::SystemInstruction, "be helpful"),
        ContextFragment::new(
            "tool",
            FragmentKind::ToolSchema,
            FragmentSource::Host,
            RegistryRevision::new("t1"),
            FragmentContent::Tool(Box::new(schema.clone())),
        ),
        text_fragment("input", FragmentKind::UserInput, "hi"),
    ];
    let plan = planner.plan(fragments).unwrap();
    assert_eq!(plan.tools(), &[schema]);
}

/// Requirement "Authoritative immutable context plan", scenario
/// "Provider request is constructed".
#[test]
fn provider_request_is_constructed_from_one_immutable_plan() {
    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(&p, &sizer, policy(100, 0));
    let schema = ToolSchema {
        name: "search".into(),
        description: "searches".into(),
        input_schema: serde_json::json!({}),
    };
    let fragments = vec![
        text_fragment("sys", FragmentKind::SystemInstruction, "be helpful"),
        ContextFragment::new(
            "tool",
            FragmentKind::ToolSchema,
            FragmentSource::Host,
            RegistryRevision::new("t1"),
            FragmentContent::Tool(Box::new(schema)),
        ),
        text_fragment("input", FragmentKind::UserInput, "hi"),
    ];
    let plan = planner.plan(fragments).unwrap();
    let request = plan.to_provider_request(ModelId::new("test-model"));
    assert_eq!(request.messages, plan.messages().to_vec());
    assert_eq!(request.tools, plan.tools().to_vec());
}

/// Requirement "Complete preflight accounting", scenario "Large tool
/// schema exceeds the budget".
#[test]
fn a_tool_schema_that_blows_the_budget_is_attributed_to_the_tool_schema_category() {
    let p = profile(300, 300, 50);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(&p, &sizer, policy(50, 0));

    let big_schema = ToolSchema {
        name: "search".into(),
        description: "x".repeat(2_000),
        input_schema: serde_json::json!({}),
    };
    let fragments = vec![
        text_fragment("sys", FragmentKind::SystemInstruction, "be helpful"),
        ContextFragment::new(
            "tool",
            FragmentKind::ToolSchema,
            FragmentSource::Host,
            RegistryRevision::new("t1"),
            FragmentContent::Tool(Box::new(big_schema)),
        ),
        text_fragment("input", FragmentKind::UserInput, "hi"),
    ];

    let err = planner.plan(fragments).unwrap_err();
    assert_eq!(err.kind, ContextErrorKind::BudgetExceeded);
    let report = err
        .report
        .expect("a budget-exceeded error carries its report");
    assert!(report.tokens_for(FragmentKind::ToolSchema) > 400);
    assert!(!report.fits_budget());
}

/// Requirement "Context-budgeted capability activation", scenario "Many
/// relevant capabilities are installed" (the planner's half).
///
/// The sub-budget is resolver discipline, and the resolver charges every
/// candidate against it before binding anything. By the time the planner
/// sees an overflow the capabilities are already bound, so refusing the
/// plan does not shed a single token — it only destroys a turn whose
/// input budget is almost entirely free. The overflow is recorded on the
/// report instead, and the enforceable limit below still bites.
#[test]
fn capability_overflow_is_recorded_rather_than_failing_a_plan_that_fits() {
    let p = profile(1_000_000, 1_000_000, 1_000);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(&p, &sizer, policy(1_000, 0).with_capability_budget(50));

    let schema = ToolSchema {
        name: "search".into(),
        description: "x".repeat(2_000),
        input_schema: serde_json::json!({}),
    };
    let fragments = vec![
        text_fragment("sys", FragmentKind::SystemInstruction, "be helpful"),
        ContextFragment::new(
            "tool",
            FragmentKind::ToolSchema,
            FragmentSource::Host,
            RegistryRevision::new("t1"),
            FragmentContent::Tool(Box::new(schema)),
        ),
        text_fragment("input", FragmentKind::UserInput, "hi"),
    ];

    let plan = planner
        .plan(fragments)
        .expect("a plan that fits still plans");
    let report = plan.budget_report();
    assert!(report.tokens_for(FragmentKind::ToolSchema) > 400);
    assert!(report.total_input_tokens < report.input_budget);
    assert_eq!(
        report.capability_overflow_tokens,
        Some(report.tokens_for(FragmentKind::ToolSchema) - 50),
        "the overflow must be visible even though it is not fatal"
    );
}

/// The other half of the same rule: relaxing the sub-budget must not
/// relax the model's window. A plan that cannot fit is still refused.
#[test]
fn capability_overflow_past_the_input_budget_still_fails() {
    let p = profile(1_000, 1_000, 100);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(&p, &sizer, policy(100, 0).with_capability_budget(50));

    let schema = ToolSchema {
        name: "search".into(),
        description: "x".repeat(20_000),
        input_schema: serde_json::json!({}),
    };
    let fragments = vec![
        text_fragment("sys", FragmentKind::SystemInstruction, "be helpful"),
        ContextFragment::new(
            "tool",
            FragmentKind::ToolSchema,
            FragmentSource::Host,
            RegistryRevision::new("t1"),
            FragmentContent::Tool(Box::new(schema)),
        ),
    ];

    let err = planner.plan(fragments).unwrap_err();
    assert_eq!(err.kind, ContextErrorKind::BudgetExceeded);
    let report = err
        .report
        .expect("a budget-exceeded error carries its report");
    assert!(!report.fits_budget());
}

#[derive(Debug)]
struct DropOptionalCompactor;

impl Compactor for DropOptionalCompactor {
    fn compact(
        &self,
        fragments: &[ContextFragment],
        _report: &BudgetReport,
        _budget: &ContextBudget,
    ) -> Result<Option<CompactionResult>, CompactionError> {
        let reduced: Vec<ContextFragment> = fragments
            .iter()
            .filter(|f| f.is_required())
            .cloned()
            .collect();
        if reduced.len() == fragments.len() {
            Ok(None)
        } else {
            Ok(Some(CompactionResult {
                fragments: reduced,
                outcome: Default::default(),
            }))
        }
    }
}

#[derive(Debug)]
struct AssertImageProjectionCompactor;

impl Compactor for AssertImageProjectionCompactor {
    fn compact(
        &self,
        fragments: &[ContextFragment],
        report: &BudgetReport,
        budget: &ContextBudget,
    ) -> Result<Option<CompactionResult>, CompactionError> {
        for fragment in fragments {
            if let FragmentContent::Message(message) = &fragment.content {
                assert!(
                    message
                        .content
                        .iter()
                        .all(|part| !matches!(part, ContentPart::Image { .. }))
                );
                assert!(fragment.token_hint.is_none());
            }
        }
        DropOptionalCompactor.compact(fragments, report, budget)
    }
}

#[test]
fn compaction_sees_projected_content_and_preserves_the_projection_report() {
    let p = profile(300, 300, 50);
    let sizer = CharRatioSizer::default().with_image_tokens(10_000);
    let planner = ContextPlanner::new(&p, &sizer, policy(50, 0))
        .with_compactor(&AssertImageProjectionCompactor);
    let mut fragments = image_history(2);
    fragments[0] = fragments[0].clone().with_token_hint(10_000);
    fragments[1] = fragments[1].clone().optional();
    fragments.push(text_fragment("padding", FragmentKind::Memory, &"x".repeat(2_000)).optional());
    let plan = planner.plan(fragments).unwrap();
    assert_eq!(plan.segments().len(), 1);
    assert_eq!(inline_image_count(&plan), 0);
    assert_eq!(plan.image_projection_report().text_only, 2);
}

#[derive(Debug)]
struct MutateRequiredCompactor;

impl Compactor for MutateRequiredCompactor {
    fn compact(
        &self,
        fragments: &[ContextFragment],
        _report: &BudgetReport,
        _budget: &ContextBudget,
    ) -> Result<Option<CompactionResult>, CompactionError> {
        let mut reduced = fragments
            .iter()
            .filter(|fragment| fragment.is_required())
            .cloned()
            .collect::<Vec<_>>();
        reduced[0].content = FragmentContent::Text("adversarial rewrite".into());
        Ok(Some(CompactionResult {
            fragments: reduced,
            outcome: Default::default(),
        }))
    }
}

#[test]
fn a_compactor_hook_can_drop_optional_fragments_to_fit() {
    let p = profile(300, 300, 50);
    let sizer = CharRatioSizer::default();
    let planner =
        ContextPlanner::new(&p, &sizer, policy(50, 0)).with_compactor(&DropOptionalCompactor);

    let optional_padding =
        text_fragment("padding", FragmentKind::Memory, &"x".repeat(2_000)).optional();
    let fragments = vec![
        text_fragment("sys", FragmentKind::SystemInstruction, "be helpful"),
        optional_padding,
        text_fragment("input", FragmentKind::UserInput, "hi"),
    ];

    let plan = planner.plan(fragments).unwrap();
    assert_eq!(plan.segments().len(), 2);
}

#[test]
fn authoritative_planner_rejects_an_adversarial_compactor() {
    let p = profile(300, 300, 50);
    let sizer = CharRatioSizer::default();
    let planner =
        ContextPlanner::new(&p, &sizer, policy(50, 0)).with_compactor(&MutateRequiredCompactor);
    let fragments = vec![
        text_fragment("sys", FragmentKind::SystemInstruction, "be helpful"),
        text_fragment("padding", FragmentKind::Memory, &"x".repeat(2_000)).optional(),
        text_fragment("input", FragmentKind::UserInput, "hi"),
    ];

    let error = planner.plan(fragments).unwrap_err();
    assert_eq!(error.kind, ContextErrorKind::Compaction);
    assert!(error.message.contains("required_content_modified"));
}

#[test]
fn required_content_that_cannot_fit_fails_even_with_a_compactor_attached() {
    let p = profile(300, 300, 50);
    let sizer = CharRatioSizer::default();
    let planner =
        ContextPlanner::new(&p, &sizer, policy(50, 0)).with_compactor(&DropOptionalCompactor);

    let huge_required = text_fragment("sys", FragmentKind::SystemInstruction, &"x".repeat(4_000));
    let fragments = vec![
        huge_required,
        text_fragment("input", FragmentKind::UserInput, "hi"),
    ];

    let err = planner.plan(fragments).unwrap_err();
    assert_eq!(err.kind, ContextErrorKind::BudgetExceeded);
    assert!(err.message.contains("required content alone"));
}

/// Exercises the task 6.x wiring: `plan_with_cache` attaches both a
/// `CachePlan` and the attached compactor's outcome to the plan it
/// returns, without changing `plan`'s own over-budget/compaction
/// contract.
#[test]
fn plan_with_cache_attaches_a_cache_plan_and_the_compactor_outcome() {
    use crate::cache::ProviderCacheCapability;
    use crate::compaction::{CompactionPolicy, StructuralCompactor};

    let p = profile(300, 300, 50);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(&p, &sizer, policy(50, 0));
    let compaction_policy = CompactionPolicy::new(RegistryRevision::new("cp-1"), 10, 5);
    let compactor = StructuralCompactor::new(compaction_policy);
    let capability = ProviderCacheCapability::full(RegistryRevision::new("cache-1"), "test");

    let optional_padding =
        text_fragment("padding", FragmentKind::Memory, &"x".repeat(2_000)).optional();
    let fragments = vec![
        text_fragment("sys", FragmentKind::SystemInstruction, "be helpful"),
        optional_padding,
        text_fragment("input", FragmentKind::UserInput, "hi"),
    ];

    let plan = planner
        .plan_with_cache(fragments, Some(&compactor), &capability, None)
        .unwrap();

    assert!(plan.cache_plan().is_some());
    assert!(!plan.compaction_outcome().is_noop());
}

#[test]
fn plan_with_cache_rejects_an_oversized_fragment_identity_before_attachment() {
    use crate::cache::ProviderCacheCapability;

    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(&p, &sizer, policy(100, 0));
    let capability =
        ProviderCacheCapability::full(RegistryRevision::new("cache-1"), "test-provider");
    let oversized_id = format!("fragment-{}", "x".repeat(128));

    let error = planner
        .plan_with_cache(
            vec![text_fragment(
                &oversized_id,
                FragmentKind::SystemInstruction,
                "stable",
            )],
            None,
            &capability,
            None,
        )
        .expect_err("unbounded fragment ids must fail closed");

    assert_eq!(error.kind, ContextErrorKind::InvalidCacheIdentity);
    assert!(error.message.contains("stable fragment id"));
}

#[test]
fn plan_with_cache_rejects_an_unsafe_profile_provider_before_attachment() {
    use crate::cache::ProviderCacheCapability;

    let mut p = profile(10_000, 10_000, 100);
    p.provider = "provider/with-raw?tenant=value".to_owned();
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(&p, &sizer, policy(100, 0));
    let capability =
        ProviderCacheCapability::full(RegistryRevision::new("cache-1"), "test-provider");

    let error = planner
        .plan_with_cache(
            vec![text_fragment(
                "system",
                FragmentKind::SystemInstruction,
                "stable",
            )],
            None,
            &capability,
            None,
        )
        .expect_err("raw provider labels must fail closed");

    assert_eq!(error.kind, ContextErrorKind::InvalidCacheIdentity);
    assert!(error.message.contains("provider"));
}

#[test]
fn plan_with_cache_rejects_an_unsafe_cache_revision_before_attachment() {
    use crate::cache::ProviderCacheCapability;

    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(&p, &sizer, policy(100, 0));
    let capability = ProviderCacheCapability::full(
        RegistryRevision::new("cache/revision-with-raw-input"),
        "test-provider",
    );

    let error = planner
        .plan_with_cache(
            vec![text_fragment(
                "system",
                FragmentKind::SystemInstruction,
                "stable",
            )],
            None,
            &capability,
            None,
        )
        .expect_err("unsafe revisions must fail closed");

    assert_eq!(error.kind, ContextErrorKind::InvalidCacheIdentity);
    assert!(error.message.contains("adapter partition revision"));
}

#[test]
fn contradictory_capability_is_normalized_before_identity_and_boundary() {
    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(&p, &sizer, policy(100, 0));
    let mut capability =
        ProviderCacheCapability::full(RegistryRevision::new("cache-contradictory"), "test");
    capability.supports_stable = false;

    let plan = planner
        .plan_with_cache(
            vec![text_fragment(
                "system",
                FragmentKind::SystemInstruction,
                "stable",
            )],
            None,
            &capability,
            None,
        )
        .expect("contradictory declarations fail closed to ordinary planning");
    let cache = plan.cache_plan().expect("cache plan remains structural");
    assert_eq!(
        cache.provider_cache.capability.contract.behavior,
        ProviderCacheBehavior::Unsupported
    );
    assert!(cache.cache_identity().is_none());
    assert_eq!(cache.expected_read_tokens(), None);
}

#[test]
fn stable_cache_without_a_host_endpoint_is_suppressed_not_routed_by_profile() {
    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let planner = ContextPlanner::new(&p, &sizer, policy(100, 0));
    let capability =
        ProviderCacheCapability::full(RegistryRevision::new("cache-without-endpoint"), "test");

    let plan = planner
        .plan_with_cache(
            vec![text_fragment(
                "system",
                FragmentKind::SystemInstruction,
                "stable",
            )],
            None,
            &capability,
            None,
        )
        .expect("ordinary execution remains available without cache partition input");
    let cache = plan.cache_plan().expect("cache plan remains structural");
    assert!(cache.cache_identity().is_none());
    assert!(!cache.provider_baseline_available);
    assert_eq!(cache.expected_read_tokens(), None);
    assert!(
        plan.to_provider_request(ModelId::new("test-model"))
            .cache_identity
            .is_none()
    );
}

#[test]
fn routing_key_isolated_by_endpoint_and_session_but_stable_for_prefix_changes() {
    use crate::cache::ProviderCacheCapability;

    let p = profile(10_000, 10_000, 100);
    let sizer = CharRatioSizer::default();
    let capability = ProviderCacheCapability::full(RegistryRevision::new("cache-1"), "test");
    let endpoint_a =
        CacheEndpointIdentity::from_opaque("endpoint-a", RegistryRevision::new("endpoint-1"));

    let planner_a = ContextPlanner::new(&p, &sizer, policy(100, 0))
        .with_cache_endpoint_identity(endpoint_a.clone())
        .with_cache_session_partition(Fingerprint::of("session-a"));
    let first = planner_a
        .plan_with_cache(
            vec![text_fragment(
                "sys",
                FragmentKind::SystemInstruction,
                "stable-v1",
            )],
            None,
            &capability,
            None,
        )
        .unwrap();
    let second = planner_a
        .plan_with_cache(
            vec![text_fragment(
                "sys",
                FragmentKind::SystemInstruction,
                "stable-v2",
            )],
            None,
            &capability,
            first.cache_plan(),
        )
        .unwrap();

    let first_identity = first.cache_plan().unwrap().cache_identity().unwrap();
    let second_identity = second.cache_plan().unwrap().cache_identity().unwrap();
    assert_ne!(first_identity.digest(), second_identity.digest());
    assert_eq!(
        first_identity.wire_cache_key(),
        second_identity.wire_cache_key()
    );

    let session_b = ContextPlanner::new(&p, &sizer, policy(100, 0))
        .with_cache_endpoint_identity(endpoint_a)
        .with_cache_session_partition(Fingerprint::of("session-b"))
        .plan_with_cache(
            vec![text_fragment(
                "sys",
                FragmentKind::SystemInstruction,
                "stable-v1",
            )],
            None,
            &capability,
            None,
        )
        .unwrap();
    let endpoint_b = ContextPlanner::new(&p, &sizer, policy(100, 0))
        .with_cache_endpoint_identity(CacheEndpointIdentity::from_opaque(
            "endpoint-b",
            RegistryRevision::new("endpoint-1"),
        ))
        .with_cache_session_partition(Fingerprint::of("session-a"))
        .plan_with_cache(
            vec![text_fragment(
                "sys",
                FragmentKind::SystemInstruction,
                "stable-v1",
            )],
            None,
            &capability,
            None,
        )
        .unwrap();
    assert_ne!(
        first_identity.wire_cache_key(),
        session_b
            .cache_plan()
            .unwrap()
            .cache_identity()
            .unwrap()
            .wire_cache_key()
    );
    assert_ne!(
        first_identity.wire_cache_key(),
        endpoint_b
            .cache_plan()
            .unwrap()
            .cache_identity()
            .unwrap()
            .wire_cache_key()
    );
}

#[test]
fn an_estimated_plan_too_close_to_the_limit_is_rejected_by_policy() {
    let p = profile(100, 100, 0);
    let sizer = CharRatioSizer::default();
    let tight =
        ContextPolicy::new(RegistryRevision::new("policy-1"), 0, 0).with_max_estimated_slack(5);
    let planner = ContextPlanner::new(&p, &sizer, tight);

    let fragments = vec![text_fragment(
        "sys",
        FragmentKind::SystemInstruction,
        &"x".repeat(380),
    )];
    let err = planner.plan(fragments).unwrap_err();
    assert_eq!(err.kind, ContextErrorKind::BudgetExceeded);
    assert!(err.message.contains("confidence margin"));
}
