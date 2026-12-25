# Star synchronization

How the catalog learns which repositories an account stars, and when it may say that a star is gone. There are two scans: a full snapshot, which has authority, and an incremental scan, which only adds.

A sync command starts the scans ([sync-scheduling](sync-scheduling.md)). The service starts neither by itself.

> Absence from a partial scan proves nothing. Only a completed full snapshot can remove a star.

## Runs

- Each attempt is a row in `sync_runs` with its mode (`full` or `incremental`), start and finish time and status: `running`, `completed`, `failed` or `cancelled`.
- A completed run stores the number of pages, items, additions and unstars. A failed run stores its reason, a [failure code](catalog-read-api.md#account) for the user and no success statistics.
- Every page takes a unit of the shared rate budget first. When the budget refuses, the run pauses: it stays open, and no star changes.
- A checkpoint is written after each stored page. An interrupted run continues at the next page and never fetches a finished page again.

Tests: `crates/catalog/tests/snapshot_flow.rs`, `crates/catalog/tests/incremental_flow.rs`.

## Full snapshot

- It reads the pages in ascending order, each once, until GitHub returns an empty page. Every listed repository gets its identity and its [current name](repository-identity.md#a-name-that-moves-to-another-repository) first. A name that moved from another repository does not fail the run.
- While it runs, readers see the previous state only.
- At the end, one transaction puts the new state in place. Readers see the whole old state or the whole new one. The transaction:
  - stars the listed repositories;
  - unstars the starred repositories that were not listed;
  - writes the append-only observations;
  - records the drift repairs and the statistics;
  - sets the watermark and clears the staging rows.
- An unstar keeps the row. It stores `observed_unstarred_at`, which is the time of the observation and not of the removal, and the run as evidence.
- A repository that stays starred keeps the `starred_at` that was recorded first.
- A failed or incomplete run records its reason and leaves the previous state unchanged. It writes no unstar.

Tests: `crates/catalog/tests/snapshot_flow.rs`.

## Drift repairs

- A repository that is starred locally but not listed gets a repair row `unstar_after_drift`. One that is unstarred locally but listed gets `restore_after_miss`.
- The rows are written in the same transaction and are unique per run and repository.
- A second full snapshot without a change at GitHub records no repairs, additions or unstars.

Tests: `crates/catalog/tests/reconciliation_flow.rs`.

## A confirmed write during a run

- A star or an unstar that GitHub confirmed through the [write path](provider-mutations.md) after a run started outranks that run, because the run can have read its pages before the write. This holds for both scans and in both directions: the run neither brings back a star that the user removed nor removes one that the user gave.
- For such a repository the run writes no star state, observation, repair or statistic of an addition or an unstar. Its name and its metadata are still taken in.
- The next run started after the write, so it judges the repository as usual. An incremental scan can pass over a star that the user gave again on GitHub during the run. The next full snapshot finds it.
- A write and the end of a run of the same account take turns: each holds the row of the account until it commits.
- The comparison uses the time at which the catalog recorded the write and the start of the run. An answer of GitHub that is older than the write although it came later is not recognized.

Tests: `crates/catalog/tests/confirmed_star_writes.rs`.

## Watermark

- A completed full snapshot sets the account's watermark to the newest `starred_at` that it saw. The watermark never moves back. An empty listing sets none.
- A run that does not complete leaves the watermark alone.

## Incremental scan

- It reads the listing from the newest star. It takes in the items that are strictly newer than the watermark, page by page.
- It stops at the first item at or below the watermark, or when the listing ends. It requests no further page.
- At completion the watermark moves to the oldest `starred_at` that the run took in, and never back.
- It never unstars, deletes or downgrades a repository. A star that it sees again keeps its first `starred_at`.
- Without a watermark, a full snapshot runs instead, and no incremental run row appears.

Tests: `crates/catalog/tests/incremental_flow.rs`, `crates/catalog/tests/incremental_mode_flow.rs`.

## Ordering gap

- An item without a valid `starred_at`, or one that is newer than the item before it, breaks the order that the scan relies on. The check also spans the last item before an interruption, which is stored as `boundary_starred_at`.
- The run then fails with the reason "starred_at ordering gap detected". Nothing from that page is taken in, the staging rows go and the watermark stays. Items from earlier pages of the run remain, because each page commits on its own.
- The caller learns that a full snapshot is needed.

Tests: `crates/catalog/tests/incremental_flow.rs`.
