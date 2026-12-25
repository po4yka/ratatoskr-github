# Repository watches and analysis requests

How a user's wish to follow a repository becomes one analysis request per change, and how Knowledge's answer is recorded. The user sees outstanding and finished requests.

## Watch

- A user has at most one watch per repository. Its trigger is `metadata_changed` and its action is `repository_analysis`.
- A watch is enabled or paused. A paused watch queues nothing.
- A watch keeps a checkpoint: the source revision that it evaluated last. The library can register a watch in two ways:
  - from the current revision, so that existing metadata is not analysed. This fails when the repository has no metadata;
  - unevaluated, so that the first evaluation queues a request. Registering again this way keeps an existing checkpoint.

## Origination

- The confirmed action `track` registers an unevaluated watch for the acting user. `metadata` and `star` do not.
- The action `untrack` disables the watch of the acting user. The checkpoint stays, so a later `track` queues a request only when the repository changed since.
- A replay of the action adds nothing. A second user who tracks the same repository gets a request of their own.
- `track` on a repository without stored metadata still queues the request after the first observation.

Tests: `services/catalog/tests/track_origination.rs`, `crates/catalog/tests/watches.rs`.

## Evaluation

- An evaluation reads stored state, not the provider's answer. An evaluation that was lost is therefore repaired by the next observation, also when GitHub answers `304`.
- When the current source revision differs from the checkpoint, the watch queues one request, and the checkpoint moves in the same transaction. A change of only the README counts.
- What makes a request new is a move of the checkpoint, not new content. When a repository goes from revision A to B and back to A, the watch queues three requests. Evaluating the current revision again creates nothing.
- Each request has its own id and its own idempotency key. The id is a UUIDv7 of the moment of the evaluation. Knowledge takes the request with the latest id as the current state of the repository, and it answers a revision that it has analysed before with the stored analysis.

Tests: `crates/catalog/tests/watch_analysis_flow.rs`, `crates/catalog/tests/watches.rs`.

## Observer

- A periodic observer refreshes the watched repositories without a user token. It runs only when the bus is configured, and its first pass starts within 5 s.
- `RATATOSKR__WATCH__OBSERVE_INTERVAL_SECONDS` is the interval: default 3600, at most 604800, and 0 turns the observer off.
- `RATATOSKR__WATCH__BATCH` is the number of repositories per pass: default 10, allowed 1 to 100.
- Repositories that were never attempted come first, then those with the oldest attempt, then those with the oldest fetch. The attempt is recorded after every outcome, so one repository that always fails cannot block the others.
- A repository without a live `owner/name` is skipped, because there is no name to ask GitHub for.
- A refused rate budget ends the pass and records no attempt.
- A repository that moved counts as a failed attempt. The observer does not follow it.

Tests: `services/catalog/tests/watch_observer.rs`.

## Request

- A request is `queued`, then `pending` after it is written to the outbox, then `completed` or `failed`. Dispatches are 1 s apart.
- The message is `evt.knowledge.repository_analysis.requested.v1`. It carries the repository identity, the owner, the attributes digest, bounded metadata and the README state: present with a blob reference, or absent with `not_found` or `not_authorized`. It never carries credentials or README bytes.
- A pending request stays pending until a matching answer arrives. It has no local expiry, because Knowledge can wait for an operator.

Tests: `crates/catalog/tests/watch_analysis_flow.rs`, `crates/catalog/tests/watch_pending_open_ended.rs`.

## Answer

- An answer settles a request only when the owner, the repository id, the numeric id, the request id and the source revision all match and the request is `pending`. Any other answer changes nothing.
- The same message again is a duplicate and changes nothing.
- A completion stores the opaque result reference and links it to the repository once per owner. The link keeps the result of the newest request, so an answer that comes late to an older request does not replace it.
- Knowledge ends a request that still waits there when a newer one for the repository arrives: `failed` with `dependency_unavailable`, retryable. The catalog stores this and sends nothing again, because the newer request covers the current state.
- A failure stores one of `source_unavailable`, `contract_invalid`, `dependency_unavailable` or `not_authorized`.

Tests: `crates/catalog/tests/watch_analysis_flow.rs`.
