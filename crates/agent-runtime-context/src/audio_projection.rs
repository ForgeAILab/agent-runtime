//! Request-local audio projection. Count user and tool clips together, including
//! the latest input: even a single message can exceed the request limit.

use agent_runtime_core::content::{ContentPart, Role, audio};

use crate::{ContextFragment, FragmentContent};

// Like the image window, advance a group at a time rather than invalidating
// the prefix on every append. The byte ceiling always wins over the count.
const STEP: usize = 4;
// ~10.7 MiB encoded, leaving headroom in the Responses 16 MiB JSON body
// and well below the 64 MiB decoded audio limit.
const MAX_BYTES: usize = 8 * 1024 * 1024;

fn count(parts: &[ContentPart]) -> usize {
    parts
        .iter()
        .map(|part| match part {
            ContentPart::Audio { .. } => 1,
            ContentPart::ToolResult(result) => count(&result.content),
            _ => 0,
        })
        .sum()
}

fn estimated_bytes(url: &str, seconds: u32) -> usize {
    if let Some((header, data)) = url.strip_prefix("data:").and_then(|s| s.split_once(',')) {
        if header.ends_with(";base64") {
            data.len().div_ceil(4).saturating_mul(3)
        } else {
            data.len()
        }
    } else {
        // Remote sizes are unknowable without I/O. Reserve 32 kHz mono PCM16.
        url.len()
            .max((seconds.max(1) as usize).saturating_mul(64_000))
    }
}

pub(crate) fn project(fragments: &mut [ContextFragment], accepts_audio: bool) {
    let total: usize = fragments
        .iter()
        .map(|fragment| match &fragment.content {
            FragmentContent::Message(message) => count(&message.content),
            _ => 0,
        })
        .sum();
    if total == 0 {
        return;
    }
    let mut clips = total - STEP * (total.saturating_sub(STEP) / STEP);
    let mut remaining = MAX_BYTES;
    for fragment in fragments.iter_mut().rev() {
        let FragmentContent::Message(message) = &mut fragment.content else {
            continue;
        };
        let supported = accepts_audio && matches!(message.role, Role::User | Role::Tool);
        if audio::project(&mut message.content, &mut |url, seconds| {
            if !supported || clips == 0 {
                return false;
            }
            let Some(left) = remaining.checked_sub(estimated_bytes(url, seconds)) else {
                // Keep a suffix, never fill a gap with an older, smaller clip.
                clips = 0;
                return false;
            };
            remaining = left;
            clips -= 1;
            true
        }) {
            fragment.token_hint = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CharRatioSizer, ContextPlan, ContextPlanner, ContextPolicy, FragmentKind, FragmentSource,
        RequestSizer,
    };
    use agent_runtime_core::catalog::{Modality, ModelLimits, ResolvedModelProfile};
    use agent_runtime_core::content::{Message, ToolResultBlock};
    use agent_runtime_core::provider::ModelId;
    use agent_runtime_registry::RegistryRevision;

    fn clip(index: usize) -> ContentPart {
        ContentPart::Audio {
            url: format!("data:audio/wav;base64,private{index}"),
            duration_seconds: 60,
            transcript: Some(format!("speech {index}")),
        }
    }

    fn plan(n: usize, audio: bool) -> ContextPlan {
        let mut profile = ResolvedModelProfile::explicit(
            "test",
            ModelId::new("test"),
            ModelLimits::new(10000, 9000, 1000),
        );
        if audio {
            profile.input_modalities.push(Modality::Audio);
        }
        let policy = ContextPolicy::new(RegistryRevision::new("1"), 100, 0);
        let input = ContextFragment::new(
            "input",
            FragmentKind::UserInput,
            FragmentSource::Host,
            RegistryRevision::new("1"),
            FragmentContent::Message(Message {
                role: Role::User,
                content: (0..n).map(clip).collect(),
            }),
        );
        ContextPlanner::new(&profile, &CharRatioSizer::default(), policy)
            .plan(vec![input])
            .unwrap()
    }

    #[test]
    fn audio_projection_precedes_sizing_and_preserves_the_prefix() {
        let text = plan(1, false);
        let placeholder = text.messages()[0].content[0].as_text().unwrap();
        assert!(
            placeholder.contains("60s")
                && placeholder.contains("speech 0")
                && !placeholder.contains("private")
        );
        assert!(text.input_tokens() < 600);
        let first = plan(8, true);
        let parts = &first.messages()[0].content;
        assert!(parts[..4].iter().all(|part| part.as_text().is_some()));
        assert_eq!(parts[0].as_text(), Some(placeholder));
        assert_eq!(&parts[4..], &(4..8).map(clip).collect::<Vec<_>>());
        assert_eq!(parts, &plan(9, true).messages()[0].content[..8]);
        assert_eq!(
            plan(2, true).input_tokens() - plan(1, true).input_tokens(),
            600
        );
    }

    #[test]
    fn audio_byte_bound_and_text_only_models_cover_nested_tool_output() {
        assert_eq!(estimated_bytes("data:audio/wav;base64,AAAA", 1), 3);
        let remote = ContentPart::Audio {
            url: "https://example.com/private".into(),
            duration_seconds: 100,
            transcript: None,
        };
        let result = |parts| {
            Message::tool_result(ToolResultBlock {
                call_id: "call".into(),
                name: "tool".into(),
                content: parts,
                is_error: false,
            })
        };
        let message = result(vec![clip(0), remote.clone(), remote.clone()]);
        let sizer = CharRatioSizer::default();
        assert_eq!(
            sizer.size_message(&message) - sizer.size_message(&result(vec![])),
            2600
        );
        let mut fragment = ContextFragment::new(
            "tool",
            FragmentKind::ToolResult,
            FragmentSource::Tool,
            RegistryRevision::new("1"),
            FragmentContent::Message(message),
        )
        .with_token_hint(42);
        for enabled in [true, false] {
            project(std::slice::from_mut(&mut fragment), enabled);
            assert_eq!(fragment.token_hint, None);
            let FragmentContent::Message(message) = &fragment.content else {
                unreachable!()
            };
            let ContentPart::ToolResult(block) = &message.content[0] else {
                unreachable!()
            };
            assert!(block.content[..2].iter().all(|p| p.as_text().is_some()));
            assert_eq!(block.content[2] == remote, enabled);
        }
    }
}
