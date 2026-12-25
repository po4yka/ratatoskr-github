# Backup policy publication

How the catalog tells Vault which repositories to preserve, and how it records Vault's decision.

## Content

- The policy is the `DesiredBackupPolicy` type of `ratatoskr-backup-contracts`, first version. It always holds the complete desired state, never a list of changes.
- A repository is included when its mode is `auto` or `tracked` and its level is `git_mirror`, `git_mirror_with_lfs` or `complete_archive`. The level is `git_mirror` when nothing else is set.
- `ignored` and unclassified repositories are left out. So are the levels `none` and `metadata_only`.
- An entry has a cadence (`eager`, `daily` or `weekly`; default `daily`), a priority (`critical`, `standard` or `bulk`; default `standard`), an optional positive size hint in bytes, and explicit exclusions (`refs_matching`, `paths_matching`).
- An entry names the catalog's own id as `repository:<uuid>`. This id is the identity of the repository, also after a rename.
- `source` is the current name on github.com, taken from the active `owner_name` alias as stored. An entry has no `source` when the catalog knows no name, or when the contract type refuses the name. A refused name writes one warning with the repository id at each publication, and the rest of the policy goes out.
- `user_ids` are the users in whose catalog the repository is, in ascending order without repetition. The rule is the one of the [read routes](catalog-read-api.md): the user stars it, has an enabled watch on it, or has it in a star list that still exists. The list is absent when there is no such user.
- The policy never contains a clone URL, a credential, a retention decision or a claim about the actual backup.

Tests: `crates/catalog/tests/backup_policy.rs`, `crates/catalog/tests/backup_policy_source.rs`.

## When it is published

- Each of these marks the policy as changed, in the transaction that makes the change:
  - a track or an untrack action, a mode request, and a confirmed new star or unstar;
  - the end of a full star snapshot and of a star list snapshot, and each star that an incremental scan stores;
  - a list filing or a list removal, and a watch that is registered, enabled or paused;
  - a new `owner/name` of a repository, or its loss to another repository;
  - every account erasure.
- A change of one repository marks the policy only when the mode of the repository is `auto` or `tracked`.
- Publication waits until 60 s have passed since the last mark. Several changes in that time give one publication, built from the state at that moment.
- The version is positive and grows only when the complete desired state differs from the last published one, names and users included. Running again without a difference publishes nothing.
- The comparison is with the last published state only. A state that returns to an earlier one gets a new version.
- The policy version and its outbox row commit together, so each version has exactly one `cmd.vault.backup_policy.apply_requested.v1` command. A retried worker cannot create another version.

Tests: `crates/catalog/tests/backup_policy_flow.rs`, `crates/catalog/tests/backup_policy_source.rs`.

## Size

- One command holds the whole policy. With 5,000 repositories and the longest names that GitHub allows, it has 1.7 MB for one user who has all of them. Each further user who has all of them adds 0.2 MB.
- The deployed broker takes messages up to 8 MiB. The relay does not send a larger command. It logs an error, sets `undeliverable_at` on the row, and the gauge `github_catalog_outbox_undeliverable` rises; see [the bus](github-bus-and-capabilities.md). Readiness does not change.
- Vault then keeps the policy that it applied last. A later version that fits is sent as usual, because each version is complete.

Tests: `crates/catalog/tests/backup_policy_source.rs`.

## Erasure of a user

- An account erasure removes the user id from every stored policy. The version, the fingerprint and the other content stay.
- It also deletes each policy command in the outbox that names the user, sent or not, and it always leads to a new version after such a deletion. That version does not name the user.
- A publication that runs at the same time finishes first, and the erasure then covers its result too.

Tests: `crates/catalog/tests/backup_policy_source.rs`.

## Stored documents

- The catalog keeps the document of the newest 20 versions and of the version that Vault applied last according to its feedback. The transaction that publishes a version clears the older ones.
- A cleared version keeps its row with the version, the digest and the time. A cleared document does not come back when Vault applies its version later.
- Nothing reads a stored document. It is evidence for a person.

Tests: `crates/catalog/tests/backup_policy_source.rs`.

## Vault's decision

- `evt.vault.backup_policy.acknowledged.v1` arrives through the inbox. The catalog stores the version, the outcome (accepted or rejected), the version that Vault applied before, and the reasons.
- A second delivery is a duplicate and leaves one record.
- An acceptance is Vault's decision about the policy. It is never evidence that a backup, a retention action or a restore happened.

Tests: `crates/catalog/tests/backup_policy_flow.rs`, `services/catalog/tests/bus.rs`.
