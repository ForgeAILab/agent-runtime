//! Shared audio accounting and text alternatives. Never fetch a clip to project it.

use super::ContentPart;
use sha2::{Digest, Sha256};

/// Audio occupies about 600 tokens per minute of model context.
pub fn tokens(duration_seconds: u32) -> u32 {
    duration_seconds.saturating_mul(10)
}

/// Stable across turns and adapters; neither a signed URL nor inline bytes are text.
pub fn placeholder(url: &str, seconds: u32, transcript: Option<&str>) -> String {
    let digest = Sha256::digest(url.as_bytes());
    let id = u32::from_be_bytes(digest[..4].try_into().unwrap());
    let mut text = format!("[audio {id:08x}: {seconds}s not included in this request]");
    if let Some(transcript) = transcript {
        text.push_str("\nTranscript: ");
        text.push_str(transcript);
    }
    text
}

/// Project clips newest first, including nested tool output. Returns whether any
/// part changed, so callers can invalidate sizing hints about the original.
pub fn project(parts: &mut [ContentPart], keep: &mut impl FnMut(&str, u32) -> bool) -> bool {
    let mut changed = false;
    for part in parts.iter_mut().rev() {
        match part {
            ContentPart::Audio {
                url,
                duration_seconds,
                transcript,
            } => {
                if !keep(url, *duration_seconds) {
                    *part = ContentPart::text(placeholder(
                        url,
                        *duration_seconds,
                        transcript.as_deref(),
                    ));
                    changed = true;
                }
            }
            ContentPart::ToolResult(result) => changed |= project(&mut result.content, keep),
            _ => {}
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::ToolOutcome;
    use serde_json::json;

    #[test]
    fn audio_roundtrips_but_neither_debug_nor_text_views_disclose_payloads() {
        let clip = ContentPart::Audio {
            url: "data:audio/wav;base64,c2VjcmV0".into(),
            duration_seconds: 60,
            transcript: Some("speech".into()),
        };
        let encoded = serde_json::to_value(&clip).unwrap();
        assert_eq!(encoded["type"], "audio");
        assert_eq!(
            serde_json::from_value::<ContentPart>(encoded).unwrap(),
            clip
        );
        let debug = format!("{clip:?}");
        assert!(!debug.contains("c2VjcmV0") && !debug.contains("speech"));
        let text = clip.text_or_audio().unwrap();
        assert_eq!(
            text,
            "[audio 0e236c1a: 60s not included in this request]\nTranscript: speech"
        );
        let outcome = ToolOutcome {
            value: json!(null),
            content: vec![clip.clone()].into(),
            is_error: false,
        };
        let block = outcome
            .clone()
            .into_result_block("call".into(), "sound", 600);
        assert_eq!(block.content, [clip]);
        assert!(
            outcome
                .into_result_block("call".into(), "sound", 599)
                .content[0]
                .as_text()
                .is_some()
        );
        assert_eq!(tokens(u32::MAX), u32::MAX);
    }
}
