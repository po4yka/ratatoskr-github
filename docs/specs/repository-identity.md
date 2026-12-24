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

## A name that moves to another repository

- One repository at a time holds a live alias.
- The newest answer of GitHub decides. When a scan, an observation or an action gets an answer that says that numeric id B has the name now, the same transaction ends the live alias of repository A and gives it to B. Upper and lower case make no difference, as at GitHub. An action counts, because it checks the numeric id and the name against GitHub's answer first.
- A keeps the ended alias as history, and has no live `owner/name` until an answer names it. A lookup of the name leads to B.
- Until then the [backup policy](vault-backup-policy-publication.md) names A without a `source`, and the [watch observer](repository-watches.md#observer) skips A.
- A scan names A again when a user stars A or has it in a list. A repository that is only tracked gets no name by itself. The user gives it back with an action, for example `track`, on the new address of A.
- The [read routes](catalog-read-api.md) show the last known name of A until then.
- The order in a listing has no effect, also when two repositories swap their names.
- A claim without an answer of GitHub (`record_alias`) on the live alias of another repository fails and changes neither repository.
- After a rename, a different repository may take the old name. The first repository keeps its superseded record.

Tests: `crates/catalog/tests/identity.rs`, `crates/catalog/tests/name_reuse.rs`, `services/catalog/tests/track_origination.rs`, `crates/catalog/tests/backup_policy_source.rs`.
