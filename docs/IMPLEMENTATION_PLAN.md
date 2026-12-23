# GitHub Catalog implementation plan

1. Scaffold service, typed config, telemetry, errors, health, and schema. *(implemented)*
2. Implement encrypted account credentials, PAT then OAuth PKCE, scopes, revoke. *(partly implemented:
   the OAuth PKCE authorization flow is planned)*
3. Implement stable repository identity, aliases, metadata, and conditional requests. *(implemented)*
4. Implement full star snapshot with atomic authority and checkpoints. *(implemented)*
5. Add safe incremental scans and scheduled reconciliation. *(implemented in the library; no bus
   consumer delivers the sync command yet)*
6. Implement native star-list snapshots. *(implemented)*
7. Add repository modes and idempotent star/list mutations with partial success. *(implemented)*
8. Publish versioned desired backup policy to Vault. *(implemented)*
9. Add metadata-delta watches and paced Knowledge analysis requests. *(implemented)*
10. Import legacy data, run shadow sync, then cut over reads and writes. *(the operator commands exist;
    the cutover is an owner decision that has not been taken)*

Definition of Done: no false removals, credentials/scopes secure, rate limits respected, mutations
audited/idempotent, the current schema and workspace GitHub-to-Vault vertical slice pass. Deferred:
broad issue/PR/discussion archival and organization administration.
