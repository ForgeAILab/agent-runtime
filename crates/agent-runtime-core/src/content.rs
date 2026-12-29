//! Neutral messages and content.
//!
//! The canonical conversation history is a `Vec<Message>`. Unlike the donor
//! implementation, which round-tripped assistant tool calls as a JSON string
//! stuffed inside a text block, tool calls and tool results are first-class
//! [`ContentPart`] variants so the loop never has to parse its own history.

pub mod audio;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use agent_runtime_registry::RegistryRevision;

use crate::error::RuntimeError;
use crate::ids::{GoalId, ToolCallId};
use crate::provider::ModelId;

/// Maximum bounded text carried by one internal turn.
pub const MAX_INTERNAL_TURN_CHARS: usize = 4_096;
/// Maximum stable internal source kind/id length.
pub const MAX_INTERNAL_SOURCE_CHARS: usize = 128;
/// Source kind of the internal turn that delivers delegated child outcomes.
pub const CHILD_COMPLETION_SOURCE_KIND: &str = "delegation.child-completion";
/// Ceiling for a child-completion internal turn. Its ordinary size is set by
/// the delegation delivery budget; the builder degrades to a compact listing
/// rather than exceed this.
pub const MAX_CHILD_COMPLETION_TURN_CHARS: usize = 2 * 1024 * 1024;

/// Who authored a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// System / developer instructions supplied by the host.
    System,
    /// End-user input.
    User,
    /// Model output.
    Assistant,
    /// A tool result fed back to the model.
    Tool,
}

/// Which unsigned reasoning a request may replay from a message's turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsignedReasoning {
    /// All of it: the message belongs to the active turn, where a thinking
    /// endpoint expects it back on a tool-call continuation.
    Active,
    /// Only parts whose recorded producer is the target. For earlier turns on
    /// an endpoint that takes its own reasoning back.
    Recorded,
    /// None of it: an earlier turn on a wire that cannot carry it.
    Omit,
}

/// The provider and model that produced a reasoning part, as recorded in a run manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningProducer {
    /// The serving provider's name.
    pub provider: String,
    /// The resolved model id.
    pub model: ModelId,
}

impl ReasoningProducer {
    /// The one rule for whether a stored reasoning part may be replayed in a
    /// request to this provider and model.
    ///
    /// A part is omitted when it cannot be validly replayed to the target:
    ///
    /// - its recorded producer is another provider or model, wherever it sits
    ///   in history, because reasoning and its signature are private to the
    ///   endpoint that produced them; or
    /// - it is unsigned and `unsigned` does not admit it for this message.
    ///
    /// A part with no recorded producer predates provenance. Its origin is
    /// unknown, so it is never treated as foreign: signed it is sent as it
    /// always was, unsigned it is sent only inside the active turn.
    fn replays(&self, recorded: Option<&Self>, signed: bool, unsigned: UnsignedReasoning) -> bool {
        let foreign = recorded.is_some_and(|recorded| recorded != self);
        let admitted = signed
            || match unsigned {
                UnsignedReasoning::Active => true,
                UnsignedReasoning::Recorded => recorded.is_some(),
                UnsignedReasoning::Omit => false,
            };
        !foreign && admitted
    }

    fn retain_reasoning(&self, content: &mut Vec<ContentPart>, unsigned: UnsignedReasoning) {
        content.retain_mut(|part| match part {
            ContentPart::Reasoning {
                signature,
                producer,
                ..
            } => self.replays(producer.as_ref(), signature.is_some(), unsigned),
            ContentPart::ToolResult(result) => {
                self.retain_reasoning(&mut result.content, unsigned);
                true
            }
            _ => true,
        });
    }
}

/// A single piece of message content.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    /// Plain text.
    Text {
        /// The text.
        text: String,
    },
    /// Model reasoning / thinking. `redacted` marks provider-encrypted or
    /// policy-hidden reasoning whose text must not be surfaced verbatim.
    Reasoning {
        /// The reasoning text (already redacted when `redacted` is set).
        text: String,
        /// Whether the reasoning content is redacted.
        #[serde(default)]
        redacted: bool,
        /// A provider-issued integrity signature for the reasoning, kept so
        /// adapters for providers that sign thinking blocks (e.g. Anthropic)
        /// can send it back verbatim. Absent for providers that do not sign.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        /// The committed output's producer. Absent in older history.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        producer: Option<ReasoningProducer>,
    },
    /// An image reference.
    Image {
        /// A URL or data URI.
        url: String,
        /// Optional provider-specific detail hint (e.g. `"high"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// Audio supplied by a user or tool.
    Audio {
        /// A data URL or remote URL.
        url: String,
        /// Length in seconds, rounded up.
        duration_seconds: u32,
        /// Optional text alternative for models without audio input.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transcript: Option<String>,
    },
    /// A tool call requested by the model.
    ToolCall(ToolCall),
    /// The canonical result of a tool call, appended to history by the runtime.
    ToolResult(ToolResultBlock),
}

impl std::fmt::Debug for ContentPart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Text { text } => f.debug_struct("Text").field("text", text).finish(),
            Self::Reasoning {
                text,
                redacted,
                signature,
                producer,
            } => f
                .debug_struct("Reasoning")
                .field("text", text)
                .field("redacted", redacted)
                .field("signature", signature)
                .field("producer", producer)
                .finish(),
            Self::Image { detail, .. } => f
                .debug_struct("Image")
                .field("detail", detail)
                .finish_non_exhaustive(),
            Self::Audio {
                duration_seconds, ..
            } => f
                .debug_struct("Audio")
                .field("duration_seconds", duration_seconds)
                .finish_non_exhaustive(),
            Self::ToolCall(call) => f.debug_tuple("ToolCall").field(call).finish(),
            Self::ToolResult(result) => f.debug_tuple("ToolResult").field(result).finish(),
        }
    }
}

impl ContentPart {
    /// A text-only adapter's view of plain text and audio input.
    pub fn text_or_audio(&self) -> Option<std::borrow::Cow<'_, str>> {
        match self {
            Self::Audio {
                url,
                duration_seconds,
                transcript,
            } => Some(audio::placeholder(url, *duration_seconds, transcript.as_deref()).into()),
            _ => self.as_text().map(Into::into),
        }
    }

    /// Convenience constructor for a text part.
    pub fn text(text: impl Into<String>) -> Self {
        ContentPart::Text { text: text.into() }
    }

    /// Returns the text if this part is a [`ContentPart::Text`].
    pub fn as_text(&self) -> Option<&str> {
        match self {
            ContentPart::Text { text } => Some(text),
            _ => None,
        }
    }
}

/// A validated tool call assembled from a provider stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    /// Stable id correlating this call to its result.
    pub id: ToolCallId,
    /// The tool name the model asked to invoke.
    pub name: String,
    /// The parsed JSON arguments.
    pub arguments: Value,
}

/// Reserved provider-only envelope for a tool loaded in place.
pub const REGISTRY_CALL: &str = "registry.call";

impl ToolCall {
    /// Decode the execution copy of a `registry.call` without rewriting the
    /// provider response. This checks syntax only, never grants authority.
    /// Checkpoint transitions use the same decoder to verify the exact copy.
    pub fn registry_target(&self) -> Result<Self, &'static str> {
        fn object(value: &Value) -> Option<Value> {
            let value = match value {
                Value::String(raw) => serde_json::from_str(raw).ok()?,
                other => other.clone(),
            };
            value.is_object().then_some(value)
        }
        let invalid = "registry.call requires a tool id and an arguments object";
        let envelope = object(&self.arguments).ok_or(invalid)?;
        if self.name != REGISTRY_CALL || envelope.as_object().is_none_or(|map| map.len() != 2) {
            return Err(invalid);
        }
        let id = envelope["id"].as_str().ok_or(invalid)?;
        let name = id.strip_prefix("tool:").unwrap_or(id);
        if name.is_empty() || name.starts_with("registry.") {
            return Err("unknown or not authorized");
        }
        Ok(Self {
            id: self.id.clone(),
            name: name.to_owned(),
            arguments: object(&envelope["arguments"]).ok_or(invalid)?,
        })
    }
}

/// The canonical, model-facing result of a tool call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResultBlock {
    /// The id of the [`ToolCall`] this result answers.
    pub call_id: ToolCallId,
    /// The tool name (for host presentation and auditing).
    pub name: String,
    /// The rendered, model-facing content of the result.
    pub content: Vec<ContentPart>,
    /// Whether the tool reported an error (the model still sees the content).
    #[serde(default)]
    pub is_error: bool,
}

/// One message in the canonical history.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    /// The author.
    pub role: Role,
    /// Ordered content parts.
    pub content: Vec<ContentPart>,
}

impl Message {
    /// Projects this message for a request to `target`, omitting the
    /// reasoning that cannot be validly replayed to it. Stored history is not
    /// changed. `unsigned` says which unsigned reasoning the message's turn and
    /// the target's wire admit.
    ///
    /// An assistant message emptied by the projection is returned empty, or
    /// as `None` when the target's wire requires assistant content. A message
    /// that was already empty is returned as it is.
    pub fn for_reasoning_replay(
        &self,
        target: &ReasoningProducer,
        unsigned: UnsignedReasoning,
        requires_nonempty_assistant_content: bool,
    ) -> Option<Self> {
        let mut message = self.clone();
        target.retain_reasoning(&mut message.content, unsigned);
        if requires_nonempty_assistant_content
            && message.role == Role::Assistant
            && message.content.is_empty()
            && !self.content.is_empty()
        {
            None
        } else {
            Some(message)
        }
    }

    /// Builds a message with a single text part.
    pub fn text(role: Role, text: impl Into<String>) -> Self {
        Self {
            role,
            content: vec![ContentPart::text(text)],
        }
    }

    /// A system message with the given text.
    pub fn system(text: impl Into<String>) -> Self {
        Self::text(Role::System, text)
    }

    /// A user message with the given text.
    pub fn user(text: impl Into<String>) -> Self {
        Self::text(Role::User, text)
    }

    /// An assistant message with arbitrary content (text and/or tool calls).
    pub fn assistant(content: Vec<ContentPart>) -> Self {
        Self {
            role: Role::Assistant,
            content,
        }
    }

    /// A tool-role message wrapping one canonical tool result.
    pub fn tool_result(block: ToolResultBlock) -> Self {
        Self {
            role: Role::Tool,
            content: vec![ContentPart::ToolResult(block)],
        }
    }

    /// Returns the tool calls contained in this message, if any.
    pub fn tool_calls(&self) -> impl Iterator<Item = &ToolCall> {
        self.content.iter().filter_map(|part| match part {
            ContentPart::ToolCall(call) => Some(call),
            _ => None,
        })
    }

    /// Concatenates the text parts of this message.
    pub fn joined_text(&self) -> String {
        let mut out = String::new();
        for part in &self.content {
            if let Some(text) = part.as_text() {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
        }
        out
    }
}

/// Host-supplied input that starts or continues a turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserInput {
    /// The content parts of the input.
    pub parts: Vec<ContentPart>,
}

impl UserInput {
    /// A text-only user input.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            parts: vec![ContentPart::text(text)],
        }
    }

    /// Converts this input into a canonical user [`Message`].
    pub fn into_message(self) -> Message {
        Message {
            role: Role::User,
            content: self.parts,
        }
    }
}

/// Content-handling posture of an internal turn instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InternalTurnSensitivity {
    /// Bounded content may be persisted under ordinary session policy.
    Public,
    /// Content requires protected session/checkpoint handling.
    Sensitive,
}

/// Optional persistent-goal generation bound to an internal turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InternalGoalBinding {
    /// Expected goal identity.
    pub id: GoalId,
    /// Expected active state generation.
    pub generation: u64,
}

/// Metadata-only provenance for an internal turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InternalTurnSource {
    /// Stable source category such as `goal`.
    pub kind: String,
    /// Stable source/component identity.
    pub id: String,
    /// Source contract revision.
    pub revision: RegistryRevision,
    /// Required content handling.
    pub sensitivity: InternalTurnSensitivity,
    /// Optional expected persistent goal generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<InternalGoalBinding>,
}

impl InternalTurnSource {
    /// Validates bounded stable source metadata.
    pub fn validate(&self) -> Result<(), RuntimeError> {
        for (field, value) in [("kind", &self.kind), ("id", &self.id)] {
            let chars = value.chars().count();
            if value.trim().is_empty() || chars > MAX_INTERNAL_SOURCE_CHARS {
                return Err(RuntimeError::config(format!(
                    "internal turn source {field} must contain 1..={MAX_INTERNAL_SOURCE_CHARS} characters"
                )));
            }
        }
        if self.goal.as_ref().is_some_and(|goal| goal.generation == 0) {
            return Err(RuntimeError::config(
                "internal goal generation must start at one",
            ));
        }
        Ok(())
    }
}

/// Exact bounded content and provenance for one internal turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InternalTurnInput {
    /// Required turn-scoped instruction content.
    pub content: String,
    /// Metadata-only attribution.
    pub source: InternalTurnSource,
}

impl InternalTurnInput {
    /// Creates and validates internal turn input.
    pub fn new(
        content: impl Into<String>,
        source: InternalTurnSource,
    ) -> Result<Self, RuntimeError> {
        let input = Self {
            content: content.into(),
            source,
        };
        input.validate()?;
        Ok(input)
    }

    /// Validates content and source bounds.
    pub fn validate(&self) -> Result<(), RuntimeError> {
        let chars = self.content.chars().count();
        let max = self.max_content_chars();
        if self.content.trim().is_empty() || chars > max {
            return Err(RuntimeError::config(format!(
                "internal turn content must contain 1..={max} characters"
            )));
        }
        self.source.validate()
    }

    /// The content bound for this input's source. Child-completion deliveries
    /// carry whole child replies within the host's delivery budget; every
    /// other source keeps the general bound.
    pub fn max_content_chars(&self) -> usize {
        if self.source.kind == CHILD_COMPLETION_SOURCE_KIND {
            MAX_CHILD_COMPLETION_TURN_CHARS
        } else {
            MAX_INTERNAL_TURN_CHARS
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_call_is_first_class_content() {
        let msg = Message::assistant(vec![
            ContentPart::text("calling a tool"),
            ContentPart::ToolCall(ToolCall {
                id: ToolCallId::new("c1"),
                name: "read".into(),
                arguments: serde_json::json!({"path": "a.txt"}),
            }),
        ]);
        assert_eq!(msg.tool_calls().count(), 1);
        assert_eq!(msg.joined_text(), "calling a tool");
    }

    #[test]
    fn message_roundtrips_through_json() {
        let msg = Message::user("hi");
        let json = serde_json::to_string(&msg).unwrap();
        let back: Message = serde_json::from_str(&json).unwrap();
        assert_eq!(msg, back);
    }

    #[test]
    fn reasoning_signature_is_optional_on_the_wire() {
        // Unsigned reasoning keeps the pre-signature wire shape...
        let unsigned = ContentPart::Reasoning {
            text: "thought".into(),
            redacted: false,
            signature: None,
            producer: None,
        };
        let json = serde_json::to_string(&unsigned).unwrap();
        assert!(!json.contains("signature"));
        // ...pre-signature payloads still deserialize...
        let back: ContentPart =
            serde_json::from_str(r#"{"type":"reasoning","text":"thought"}"#).unwrap();
        assert_eq!(
            back,
            ContentPart::Reasoning {
                text: "thought".into(),
                redacted: false,
                signature: None,
                producer: None,
            }
        );
        // ...and a signature round-trips verbatim when present.
        let signed = ContentPart::Reasoning {
            text: "thought".into(),
            redacted: false,
            signature: Some("sig-abc".into()),
            producer: None,
        };
        let json = serde_json::to_string(&signed).unwrap();
        let back: ContentPart = serde_json::from_str(&json).unwrap();
        assert_eq!(back, signed);

        // A provider may issue a thought signature without a summary. The
        // empty text is intentional continuation state, not an absent part.
        let signature_only = ContentPart::Reasoning {
            text: String::new(),
            redacted: true,
            signature: Some("sig-only".into()),
            producer: None,
        };
        let json = serde_json::to_string(&signature_only).unwrap();
        let back: ContentPart = serde_json::from_str(&json).unwrap();
        assert_eq!(back, signature_only);
    }

    #[test]
    fn reasoning_producer_is_optional_and_roundtrips() {
        let legacy =
            r#"{"type":"reasoning","text":"thought","redacted":true,"signature":"sig-abc"}"#;
        let mut part: ContentPart = serde_json::from_str(legacy).unwrap();
        assert_eq!(serde_json::to_string(&part).unwrap(), legacy);
        if let ContentPart::Reasoning { producer, .. } = &mut part {
            *producer = Some(ReasoningProducer {
                provider: "provider-a".into(),
                model: ModelId::new("model-a"),
            });
        }
        let encoded = serde_json::to_string(&part).unwrap();
        assert_eq!(serde_json::from_str::<ContentPart>(&encoded).unwrap(), part);
    }

    #[test]
    fn reasoning_projection_preserves_legacy_parts_text_and_tool_calls() {
        let current = ReasoningProducer {
            provider: "provider-a".into(),
            model: ModelId::new("model-a"),
        };
        let signed = |producer| ContentPart::Reasoning {
            text: "signed thought".into(),
            redacted: true,
            signature: Some("sig-abc".into()),
            producer,
        };
        let legacy = signed(None);
        let own = signed(Some(current.clone()));
        let visible = ContentPart::text("visible");
        let call = ContentPart::ToolCall(ToolCall {
            id: ToolCallId::new("call-1"),
            name: "probe".into(),
            arguments: serde_json::json!({}),
        });
        for foreign in [
            ReasoningProducer {
                provider: "provider-b".into(),
                ..current.clone()
            },
            ReasoningProducer {
                model: ModelId::new("model-b"),
                ..current.clone()
            },
            ReasoningProducer {
                provider: "Provider-a".into(),
                ..current.clone()
            },
            ReasoningProducer {
                model: ModelId::new("Model-a"),
                ..current.clone()
            },
        ] {
            let message = Message::assistant(vec![
                legacy.clone(),
                own.clone(),
                signed(Some(foreign)),
                visible.clone(),
                call.clone(),
            ]);
            let canonical = message.clone();
            assert_eq!(
                message
                    .for_reasoning_replay(&current, UnsignedReasoning::Active, false)
                    .unwrap()
                    .content,
                vec![legacy.clone(), own.clone(), visible.clone(), call.clone()]
            );
            assert_eq!(message, canonical);
        }
    }

    #[test]
    fn reasoning_projection_omits_only_newly_empty_assistants_when_required() {
        let current = ReasoningProducer {
            provider: "provider-a".into(),
            model: ModelId::new("model-a"),
        };
        let foreign = Message::assistant(vec![ContentPart::Reasoning {
            text: "foreign payload".into(),
            redacted: true,
            signature: Some("foreign-signature".into()),
            producer: Some(ReasoningProducer {
                provider: "provider-b".into(),
                ..current.clone()
            }),
        }]);
        assert_eq!(
            foreign.for_reasoning_replay(&current, UnsignedReasoning::Active, false),
            Some(Message::assistant(vec![]))
        );
        assert_eq!(
            foreign.for_reasoning_replay(&current, UnsignedReasoning::Active, true),
            None
        );
        let empty = Message::assistant(vec![]);
        assert_eq!(
            empty.for_reasoning_replay(&current, UnsignedReasoning::Active, true),
            Some(empty.clone())
        );
    }

    #[test]
    fn reasoning_projection_preserves_tool_results_and_filters_nested_parts() {
        let current = ReasoningProducer {
            provider: "provider-a".into(),
            model: ModelId::new("model-a"),
        };
        let legacy = ContentPart::Reasoning {
            text: "legacy thought".into(),
            redacted: false,
            signature: None,
            producer: None,
        };
        let mut block = ToolResultBlock {
            call_id: ToolCallId::new("call-1"),
            name: "probe".into(),
            content: vec![
                ContentPart::Reasoning {
                    text: "foreign payload".into(),
                    redacted: true,
                    signature: Some("foreign-signature".into()),
                    producer: Some(ReasoningProducer {
                        provider: "provider-b".into(),
                        ..current.clone()
                    }),
                },
                legacy,
                ContentPart::text("result"),
            ],
            is_error: true,
        };
        let canonical = Message::tool_result(block.clone());
        block.content.remove(0);
        assert_eq!(
            canonical.for_reasoning_replay(&current, UnsignedReasoning::Active, true),
            Some(Message::tool_result(block))
        );
        assert_eq!(canonical.content.len(), 1);
        let ContentPart::ToolResult(original) = &canonical.content[0] else {
            panic!("tool result retained")
        };
        assert_eq!(original.content.len(), 3);
    }

    #[test]
    fn reasoning_projection_sheds_unsigned_reasoning_only_from_earlier_turns() {
        let current = ReasoningProducer {
            provider: "provider-a".into(),
            model: ModelId::new("model-a"),
        };
        let reasoning =
            |signature: Option<&str>, producer: Option<ReasoningProducer>| ContentPart::Reasoning {
                text: "thought".into(),
                redacted: false,
                signature: signature.map(str::to_owned),
                producer,
            };
        let unsigned_legacy = reasoning(None, None);
        let unsigned_own = reasoning(None, Some(current.clone()));
        let signed_legacy = reasoning(Some("sig"), None);
        let signed_own = reasoning(Some("sig"), Some(current.clone()));
        let visible = ContentPart::text("answer");
        let message = Message::assistant(vec![
            unsigned_legacy.clone(),
            unsigned_own.clone(),
            signed_legacy.clone(),
            signed_own.clone(),
            visible.clone(),
        ]);
        // The active turn keeps every replayable thought, signed or not.
        assert_eq!(
            message.for_reasoning_replay(&current, UnsignedReasoning::Active, false),
            Some(message.clone())
        );
        // An earlier turn keeps only what a signature vouches for.
        assert_eq!(
            message
                .for_reasoning_replay(&current, UnsignedReasoning::Omit, false)
                .unwrap()
                .content,
            vec![signed_legacy.clone(), signed_own.clone(), visible.clone()]
        );
        // An endpoint that takes its own thoughts back gets those it is
        // known to have produced, and not one of unknown origin.
        assert_eq!(
            message
                .for_reasoning_replay(&current, UnsignedReasoning::Recorded, false)
                .unwrap()
                .content,
            vec![unsigned_own.clone(), signed_legacy, signed_own, visible]
        );
        // An unsigned-only assistant message empties, and is omitted only for
        // a wire that requires assistant content.
        let only_unsigned = Message::assistant(vec![unsigned_legacy, unsigned_own]);
        assert_eq!(
            only_unsigned.for_reasoning_replay(&current, UnsignedReasoning::Omit, false),
            Some(Message::assistant(vec![]))
        );
        assert_eq!(
            only_unsigned.for_reasoning_replay(&current, UnsignedReasoning::Omit, true),
            None
        );
        assert_eq!(
            only_unsigned.for_reasoning_replay(&current, UnsignedReasoning::Active, true),
            Some(only_unsigned.clone())
        );
    }

    #[test]
    fn reasoning_projection_omits_foreign_reasoning_inside_the_active_turn() {
        let current = ReasoningProducer {
            provider: "provider-a".into(),
            model: ModelId::new("model-a"),
        };
        let foreign = ContentPart::Reasoning {
            text: "thought".into(),
            redacted: false,
            signature: None,
            producer: Some(ReasoningProducer {
                provider: "provider-b".into(),
                ..current.clone()
            }),
        };
        let message = Message::assistant(vec![foreign, ContentPart::text("answer")]);
        for unsigned in [
            UnsignedReasoning::Active,
            UnsignedReasoning::Recorded,
            UnsignedReasoning::Omit,
        ] {
            assert_eq!(
                message
                    .for_reasoning_replay(&current, unsigned, false)
                    .unwrap()
                    .content,
                vec![ContentPart::text("answer")]
            );
        }
    }

    #[test]
    fn reasoning_projection_drops_foreign_gemini_builtin_step_envelopes() {
        let gemini = ReasoningProducer {
            provider: "google".into(),
            model: ModelId::new("gemini-4-argon"),
        };
        let other = ReasoningProducer {
            provider: "anthropic".into(),
            model: ModelId::new("claude-test"),
        };
        let envelope = ContentPart::Reasoning {
            text: String::new(),
            redacted: true,
            signature: Some(
                "agent-runtime.gemini.builtin-step.v1:{\"after_call\":null,\"step\":{\"type\":\"google_search_call\",\"signature\":\"opaque\"}}"
                    .into(),
            ),
            producer: Some(gemini),
        };
        let message = Message::assistant(vec![envelope, ContentPart::text("answer")]);

        assert_eq!(
            message
                .for_reasoning_replay(&other, UnsignedReasoning::Active, false)
                .unwrap()
                .content,
            vec![ContentPart::text("answer")]
        );
    }

    #[test]
    fn internal_turn_input_is_bounded_and_roundtrips() {
        let input = InternalTurnInput::new(
            "Continue the current goal.",
            InternalTurnSource {
                kind: "goal".into(),
                id: "harness.goal.state".into(),
                revision: RegistryRevision::new("goal-controller-v1"),
                sensitivity: InternalTurnSensitivity::Public,
                goal: Some(InternalGoalBinding {
                    id: GoalId::new("goal-1"),
                    generation: 2,
                }),
            },
        )
        .unwrap();
        let encoded = serde_json::to_string(&input).unwrap();
        let decoded: InternalTurnInput = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, input);
    }

    #[test]
    fn only_child_completion_turns_exceed_the_general_bound() {
        let source = |kind: &str| InternalTurnSource {
            kind: kind.into(),
            id: "cursor-1".into(),
            revision: RegistryRevision::new("source-v1"),
            sensitivity: InternalTurnSensitivity::Sensitive,
            goal: None,
        };
        let long = "a child's report\n".repeat(1_000);
        assert!(long.chars().count() > MAX_INTERNAL_TURN_CHARS);

        InternalTurnInput::new(long.clone(), source(CHILD_COMPLETION_SOURCE_KIND))
            .expect("a delivery may carry a whole child reply");
        let error = InternalTurnInput::new(long, source("watcher"))
            .expect_err("other internal turns keep the general bound");
        assert!(error.message.contains("1..=4096"), "{error}");
        assert!(
            InternalTurnInput::new(
                "x".repeat(MAX_CHILD_COMPLETION_TURN_CHARS + 1),
                source(CHILD_COMPLETION_SOURCE_KIND),
            )
            .is_err()
        );
    }
}
