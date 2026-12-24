# Repository identity

How the catalog knows that two observations are the same GitHub repository, also after a rename or a transfer. Every other part of the catalog refers to this identity.

## Identity

- Each GitHub repository exists once. Its internal id is generated (UUIDv7), never changes, and differs from the provider's id.
- GitHub's numeric repository id is unique in the catalog. An upsert with a known numeric id returns the existing internal id and creates nothing.

## Aliases

- `owner/name`, the web URL and the clone URL are aliases of the kinds `owner_name`, `html_url` and `clone_url`. They are never an identity.
- An alias is `active`, `superseded` or `released`. A repository has at most one active alias of each kind.
- A lookup by kind and value returns the repository that holds the active alias. Without one, a superseded alias still leads to its repository. An alias that was never recorded leads to nothing.

## Rename and transfer

- Every observation of a name is rename evidence, also when it does not say what the name was before, as in a listing of stars. It activates the new alias on the same repository and marks every other active alias of that kind as superseded. All of them resolve to the same internal id.
- A repository that takes an earlier name again gets that alias back as the active one.
- A changed `owner/name` of a mirrored repository marks the [backup policy](vault-backup-policy-publication.md) as changed.
- A transfer to another owner works the same way, because the numeric id stays the same. No second repository appears.

## Collisions

- One repository at a time holds a live alias. A claim on the live alias of another repository fails and changes neither repository.
- After a rename, a different repository may claim the old name. It then holds the live alias, and the first repository keeps its superseded record.

Tests: `crates/catalog/tests/identity.rs`, `crates/catalog/tests/backup_policy_source.rs`.
