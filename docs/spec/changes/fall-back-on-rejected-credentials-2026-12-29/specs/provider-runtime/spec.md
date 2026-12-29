## ADDED Requirements

### Requirement: Rejected credential fallback

After the existing single renewal opportunity, an Auth failure SHALL advance
only under the normal replay fence, skipping candidates sharing the rejected
provider and credential. The runtime MUST retain the original failure if no
alternative remains.

#### Scenario: Another binding is available

- **WHEN** renewal fails before progress and replay is safe
- **THEN** the next distinct binding serves the turn with reason `credential_rejected`
- **AND** the next user turn starts on the primary

#### Scenario: No safe alternative

- **WHEN** output started or only the rejected binding remains
- **THEN** the same authentication error ends the turn without a switch
