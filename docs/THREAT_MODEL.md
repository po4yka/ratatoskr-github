# GitHub Catalog threat model

## Assets

PAT credentials, private repository metadata, star/list intent, organization visibility, provider mutation authority, rate budgets, and backup policy.

## Threats and controls

- **Token theft/overscope:** encrypted least-privilege credentials, scope display, rotation, no token propagation.
- **Account mix-up:** an operator names the Ratatoskr user, and a replacement token of another GitHub user is refused.
- **Token that outlives an erasure:** erasure does not revoke the token at GitHub, so its outcome says that the token stays valid at GitHub.
- **False unstar/list removal:** only complete snapshots authorize absence; interrupted pages cannot commit.
- **Duplicate external mutation:** idempotency, current-state checks, serialized account writes, audit.
- **Forged/replayed confirmation:** Edge identity, opaque caller-owned confirmation evidence, account-owner/scope recheck, and owner-bound single-use action key. Callback authority remains in Telegram/Platform; this service never trusts presentation labels.
- **Private metadata leak:** owner authorization before query/event/projection and safe telemetry.
- **Rate-limit exhaustion:** conditional requests, checkpoints, budgets, retry-after, bounded concurrency.
- **Policy escalation:** explicit consent and audit for star/track/pin/complete archive changes.
- **Webhook/API spoofing:** signed/verified callbacks where used and provider response validation.

Re-review for GitHub App installation mode, organization-wide administration, webhooks, issue/release backup, or public sharing.
