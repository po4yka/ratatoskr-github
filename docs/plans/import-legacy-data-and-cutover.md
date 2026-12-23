# Legacy import and cutover

## Goal

Move the retired service's GitHub data into the catalog on real data, and switch reads and then writes with the owner's approval. The code and the synthetic tests are done; `docs/specs/legacy-catalog-transition.md` describes them. What remains is operator work.

## Decisions

- The runbook is `docs/cutover/legacy-github-catalog.md`. This plan adds no second procedure.
- The archive is restored into an isolated, read-only database, because the import must not be able to change its source.
- Only redacted reports and their digests are kept. The archive, the owner map and the credentials never enter the repository.
- No service command activates anything, because routing belongs to the owner and lives outside this repository.
- Reads come before writes, so that a wrong catalog cannot change GitHub.

## Open steps

1. Restore the real archive into an isolated read-only database. Run the import, the reconnects and `shadow-legacy` as the runbook says. Keep the redacted reports, and let the owner review them.
2. Get the owner's explicit approval for one clean report digest together with a green gate. The owner then activates reads outside this repository. Observe the stability window, and get a separate approval before writes.
3. If something regresses, follow the rollback: disable catalog writes, restore the previous reads, keep the catalog evidence and do not import again. Otherwise record the observed result.

## Check

- `cutover-readiness --source-id <label>` returns the digest that the owner approved.
- The report has `cutover_reviewable: true`, repeated over a full cycle.
- The owner confirmed the stability window for reads, and later for writes.
