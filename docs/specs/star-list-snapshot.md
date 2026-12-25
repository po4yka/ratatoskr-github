# Star lists

How the catalog mirrors GitHub's native star lists and the repositories in them. These lists belong to GitHub. They are not Ratatoskr collections.

## Run

- A snapshot is a row in `sync_runs` with the mode `star_lists`, start and finish time, a status and, when it completes, the number of pages, memberships, lists, additions and removals.
- It reads the GraphQL listing page by page. It ends at the page that GitHub marks as the last one (`hasNextPage` is false), also when that page has a cursor, or at an empty page. A page with lists that announces a next page without a cursor fails the run with `provider_unavailable`, because the next request would read the first page again. Each page takes a unit of the shared rate budget first. When the budget refuses, the run pauses and no list changes.
- A checkpoint with the continuation token is written after each stored page. An interrupted run continues from that token and never fetches a finished page again.
- Every listed repository gets its identity before the lists change.
- A list with more items than one provider page is a truncated listing. The run fails and names the list, the staging rows go, and nothing from the run is applied.
- A failed or incomplete run records its reason and a [failure code](catalog-read-api.md#account), and leaves the lists and memberships as they were.

Tests: `crates/catalog/tests/list_snapshot_flow.rs`.

## Swap

- A completed run replaces the state in one transaction. Readers see the whole old state or the whole new one.
- The provider's node id identifies a list, so a renamed list keeps its row and gets its new name.
- A pair that is no longer listed becomes a non-member, with the observation time and the run as evidence.
- A list that is no longer listed gets the status `removed`, with an observation time and the run as evidence, and all its memberships end in the same transaction. The row and its observations are never deleted. A list that appears again becomes active again.
- Membership observations are append-only. GitHub gives no time for an addition or a removal, so the catalog stores observation times only and invents nothing.

Tests: `crates/catalog/tests/list_snapshot_authority_flow.rs`.

## Relation to stars

- Membership and star state are independent. A repository can be a member while it is unstarred, or without any star record.
- No list operation creates, changes or removes a star.

## Reading

- `current_star_lists` returns the active lists of an account, and `current_list_members` returns the current members of a list. Both show completed state only.

Tests: `crates/catalog/tests/list_snapshot_authority_flow.rs`, `crates/catalog/tests/fixtures_contract.rs`.

## Known gap

- A list without repositories leaves no staged row. A new empty list is therefore not recorded, and a known list that becomes empty is marked `removed`.
