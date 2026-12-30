use std::collections::BTreeSet;

use super::*;

/// A canonical cut plus the user messages poking through it. Positions stay
/// absolute, so extending the suffix never renumbers an existing fragment.
pub(super) struct Cut {
    pub(super) prefix: usize,
    pub(super) users: Vec<usize>,
}

impl Cut {
    pub(super) fn omits(&self, index: usize) -> bool {
        index < self.prefix && self.users.binary_search(&index).is_err()
    }

    pub(super) fn count(&self) -> usize {
        self.prefix - self.users.len()
    }
}

/// Return indivisible ranges, closing a parallel batch only on its last result.
fn groups(history: &[Message]) -> Option<Vec<std::ops::Range<usize>>> {
    let mut pending = BTreeSet::new();
    let mut start = 0;
    let mut groups = Vec::new();
    for (i, message) in history.iter().enumerate() {
        for part in &message.content {
            match part {
                ContentPart::ToolCall(call) if !pending.insert(&call.id) => return None,
                ContentPart::ToolResult(result) if !pending.remove(&result.call_id) => return None,
                _ => {}
            }
        }
        if pending.is_empty() {
            groups.push(start..i + 1);
            start = i + 1;
        }
    }
    pending.is_empty().then_some(groups)
}

pub(super) fn select(
    history: &[Message],
    active: Option<usize>,
    policy: &SemanticSummaryPolicy,
    sizer: &dyn RequestSizer,
) -> Option<Cut> {
    let mut budget = policy.retain_user_tokens;
    let mut users = Vec::new();
    for (i, message) in history
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, m)| m.role == Role::User)
    {
        // The accepted input and all steers belong to the live turn, not
        // the historical-user budget.
        if active.is_none_or(|start| i < start) {
            let Some(left) = budget.checked_sub(u64::from(sizer.size_message(message))) else {
                break;
            };
            budget = left;
        }
        users.push(i);
    }
    users.reverse();
    let mut remaining = policy
        .retain_exchange_tokens
        .unwrap_or_else(|| 20_000.max(policy.input_budget_tokens / 10));
    let mut prefix = history.len();
    let mut kept = false;
    // A closing answer or a delivery after the results does not displace the
    // last batch. In plain chat the last answer is itself the newest exchange.
    let ranges = groups(history)?;
    let start = active
        .or_else(|| history.iter().rposition(|m| m.role == Role::User))
        .unwrap_or(0);
    let last_batch = ranges
        .iter()
        .rev()
        .find(|r| r.start >= start && history[r.start].tool_calls().next().is_some());
    for group in ranges.iter().rev() {
        if history[group.start].role == Role::User && group.len() == 1 {
            if users.binary_search(&group.start).is_err() {
                break;
            }
        } else {
            let cost = tokens(&history[group.clone()], sizer);
            if kept && cost > remaining && last_batch.is_none_or(|last| group.start < last.start) {
                break;
            }
            remaining = remaining.saturating_sub(cost);
            kept = true;
        }
        prefix = group.start;
    }
    users.retain(|&i| i < prefix);
    let cut = Cut { prefix, users };
    (kept && cut.count() > 0).then_some(cut)
}

pub(super) fn tokens(history: &[Message], sizer: &dyn RequestSizer) -> u64 {
    history
        .iter()
        .map(|m| u64::from(sizer.size_message(m)))
        .sum()
}

pub(super) fn render(notes: &str, attachments: &[SummaryAttachment]) -> String {
    let mut body = notes.to_owned();
    for attachment in attachments {
        body.push_str("\n\n");
        body.push_str(&attachment.label);
        body.push_str(":\n");
        body.push_str(&attachment.text);
    }
    body
}

pub(super) fn valid_purpose(purpose: &str) -> bool {
    !purpose.trim().is_empty() && purpose.len() <= 128 && !purpose.contains(char::is_control)
}

impl SemanticSummaryState {
    pub(super) fn revision(&self) -> RegistryRevision {
        let mut content = [
            self.source_fingerprint.as_str(),
            self.model_revision.as_str(),
            &self.purpose,
            &self.summary,
        ]
        .join("\n");
        // Keep existing v1 revisions byte-for-byte when no extension is used.
        if !self.attachments.is_empty()
            || !self.retained_users.is_empty()
            || self.canonical_session.is_some()
        {
            content = serde_json::to_string(&(
                content,
                &self.attachments,
                &self.retained_users,
                &self.canonical_session,
            ))
            .expect("serializable summary fields");
        }
        RegistryRevision::from_content(content)
    }

    pub(super) fn omitted(&self, index: usize) -> bool {
        index < self.omit_prefix && self.retained_users.binary_search(&index).is_err()
    }
}

pub(super) fn decode(
    persisted: &VersionedSessionState,
) -> Result<SemanticSummaryState, RuntimeError> {
    let state: SemanticSummaryState = serde_json::from_value(persisted.value.clone())
        .map_err(|_| RuntimeError::conflict("malformed protected semantic summary"))?;
    let expected = match state.sensitivity {
        Sensitivity::Public => ArtifactSensitivity::Public,
        _ => ArtifactSensitivity::Sensitive,
    };
    let valid_source = match (&state.source_artifact, &state.canonical_session) {
        (Some(reference), None) => {
            reference.validate().is_ok()
                && reference.byte_length > 0
                && reference.provenance.purpose == state.purpose
                && reference.sensitivity == expected
        }
        (None, Some(session)) => !session.as_str().is_empty(),
        _ => false,
    };
    if state.schema_version != SEMANTIC_SUMMARY_STATE_SCHEMA_VERSION
        || !valid_purpose(&state.purpose)
        || state.sensitivity == Sensitivity::Secret
        || persisted.sensitivity != SessionStateSensitivity::Sensitive
        || state.omit_prefix <= state.retained_users.len()
        || state
            .retained_users
            .windows(2)
            .any(|pair| pair[0] >= pair[1])
        || state
            .retained_users
            .last()
            .is_some_and(|&i| i >= state.omit_prefix)
        || state.model_id.trim().is_empty()
        || state.summary.trim().is_empty()
        || state
            .attachments
            .iter()
            .any(|item| item.label.trim().is_empty() || item.text.trim().is_empty())
        || !valid_source
    {
        return Err(RuntimeError::conflict(
            "protected semantic summary state failed validation",
        ));
    }
    if state.summary_revision != state.revision() {
        return Err(RuntimeError::conflict(
            "protected semantic summary revision failed validation",
        ));
    }
    Ok(state)
}

/// Stream the canonical v1 JSON into the fingerprint without allocating a
/// second base64 history. The optional artifact uses placeholders instead.
pub(super) fn fingerprint(history: &[Message]) -> Result<Fingerprint, RuntimeError> {
    struct Writer(agent_runtime_registry::FingerprintHasher);
    impl std::io::Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.bytes(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = Writer(agent_runtime_registry::FingerprintHasher::new());
    serde_json::to_writer(&mut writer, history)
        .map_err(|_| RuntimeError::internal("cannot fingerprint semantic source"))?;
    Ok(writer.0.finish())
}

pub(super) fn verify(
    history: &[Message],
    prefix: usize,
    users: &[usize],
    expected: &Fingerprint,
) -> Result<(), RuntimeError> {
    verify_users(history, prefix, users)?;
    verify_prefix(history, prefix, expected)
}

pub(super) fn verify_users(
    history: &[Message],
    prefix: usize,
    users: &[usize],
) -> Result<(), RuntimeError> {
    if prefix > history.len() || users.iter().any(|&i| history[i].role != Role::User) {
        return Err(history_conflict());
    }
    Ok(())
}

fn history_conflict() -> RuntimeError {
    RuntimeError::conflict("semantic summary source no longer matches canonical history")
}

pub(super) fn verify_prefix(
    history: &[Message],
    prefix: usize,
    expected: &Fingerprint,
) -> Result<(), RuntimeError> {
    if groups(&history[..prefix]).is_none() || fingerprint(&history[..prefix])? != *expected {
        return Err(history_conflict());
    }
    Ok(())
}

pub(super) fn original(messages: &[Message]) -> Vec<u8> {
    fn strip(parts: &mut [ContentPart]) {
        for part in parts {
            match part {
                ContentPart::Image { .. } => {
                    *part = ContentPart::text("[image in canonical history]")
                }
                ContentPart::ToolResult(block) => strip(&mut block.content),
                _ => {}
            }
        }
    }
    let mut bytes = vec![b'['];
    for (i, message) in messages.iter().enumerate() {
        if i != 0 {
            bytes.push(b',');
        }
        let mut message = message.clone();
        strip(&mut message.content);
        serde_json::to_writer(&mut bytes, &message).expect("serializable canonical message");
    }
    bytes.push(b']');
    bytes
}
