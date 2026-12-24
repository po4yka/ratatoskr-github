# Repository metadata

The current metadata of each repository, its README, and a short history of what was observed. Watches and analysis requests read this state.

## Projection

- One row per repository holds the description, primary language, stargazer count, topics, default branch and last push time.
- A refresh sends the stored validator, so GitHub can answer that nothing changed.

## Source revisions

- The source identity is a SHA-256 over the attributes that analysis reads (full name, description and language) and the README state.
- A new source identity updates the projection and appends exactly one revision. The same identity appends nothing.
- A change of only stars, topics or push time is not a new revision. The projection then keeps its old values, and only the fetch time moves.
- A `304` answer changes neither the projection nor the history. It moves the fetch time, and the stored revision stays the current one.
- At most 10 revisions remain per repository. The oldest ones go first.
- A change becomes an analysis request only through a watch. Watches are evaluated after every observation, also after an unchanged one; see [repository-watches](repository-watches.md).

Tests: `crates/catalog/tests/metadata.rs`, `crates/catalog/tests/observe_flow.rs`.

## Profile

- `repository_profiles` holds what GitHub last said about a repository, for the [read routes](catalog-read-api.md): description, language, stars, forks, last push and the time of the fetch.
- Every page of a starred listing, full or incremental, and every fresh metadata answer replaces it. That needs no extra request. An unchanged (`304`) answer moves the time of the fetch.
- An incremental scan stops at the first known star, so only a full snapshot or an observation refreshes an older star.
- A profile makes no revision and no analysis request, and it proves nothing about a star. A run that fails later keeps the profiles of the pages it read.

Tests: `crates/catalog/tests/user_catalog.rs`.

## README

- After a fresh metadata answer the catalog asks for the README, also with a conditional request. That request takes its own unit of the rate budget. When the budget refuses it, nothing of the observation is applied.
- The bytes are stored once per SHA-256, as an immutable blob with the owner `ratatoskr-github` and the media type `text/markdown`.
- A README that does not exist, or that the catalog may not read, is recorded as absent with that reason.
- README bytes and credentials never enter a message. Knowledge reads the bytes through [the byte route](github-bus-and-capabilities.md#readme-bytes-for-knowledge).

Tests: `crates/catalog/tests/readme_observations.rs`.
