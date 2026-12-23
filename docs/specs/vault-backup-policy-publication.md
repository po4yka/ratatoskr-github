# Backup policy publication

How the catalog tells Vault which repositories to preserve, and how it records Vault's decision.

## Content

- The policy is the `DesiredBackupPolicy` type of `ratatoskr-backup-contracts`, first version. It always holds the complete desired state, never a list of changes.
- A repository is included when its mode is `auto` or `tracked` and its level is `git_mirror`, `git_mirror_with_lfs` or `complete_archive`. The level is `git_mirror` when nothing else is set.
- `ignored` and unclassified repositories are left out. So are the levels `none` and `metadata_only`.
- An entry has a cadence (`eager`, `daily` or `weekly`; default `daily`), a priority (`critical`, `standard` or `bulk`; default `standard`), an optional positive size hint in bytes, and explicit exclusions (`refs_matching`, `paths_matching`).
- An entry names the catalog's own id as `repository:<uuid>`. The policy never contains a GitHub alias, a clone URL, a credential, a retention decision or a claim about the actual backup.

Tests: `crates/catalog/tests/backup_policy.rs`.

## When it is published

- A track action, a mode request, a confirmed new star or unstar, and an account erasure that deletes a repository mark the policy as changed.
- A star snapshot and an incremental scan can change `auto` without marking the policy. The next marked change then includes the difference.
- Publication waits until 60 s have passed since the last mark. Several changes in that time give one publication, built from the state at that moment.
- The version is positive and grows only when the complete desired state differs from the last published one. Running again without a difference publishes nothing.
- The policy version and its outbox row commit together, so each version has exactly one `cmd.vault.backup_policy.apply_requested.v1` command. A retried worker cannot create another version.

Tests: `crates/catalog/tests/backup_policy_flow.rs`.

## Vault's decision

- `evt.vault.backup_policy.acknowledged.v1` arrives through the inbox. The catalog stores the version, the outcome (accepted or rejected), the version that Vault applied before, and the reasons.
- A second delivery is a duplicate and leaves one record.
- An acceptance is Vault's decision about the policy. It is never evidence that a backup, a retention action or a restore happened.

Tests: `crates/catalog/tests/backup_policy_flow.rs`, `services/catalog/tests/bus.rs`.
