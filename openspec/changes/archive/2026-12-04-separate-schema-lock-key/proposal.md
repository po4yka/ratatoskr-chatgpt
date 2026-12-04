## Why

`apply_schema` holds the advisory lock `SCHEMA_LOCK_KEY = 0x7261_7461_736b_7201` while it applies the schema. `ratatoskr-platform` holds the same key for its own schema application. All services share one PostgreSQL database
(`ratatoskr-workspace/docs/DEPLOYMENT_TARGET.md`), and an advisory lock is scoped to a database, so
the two services can wait for each other. The comment on the constant says the key "must never collide with another service's lock in a shared cluster", but nothing checked that. Platform held the key first (commit `ba0bff1`, 2026-08-20); this service copied it on 2026-08-25 (commit `19e8705`).

## What Changes

- `SCHEMA_LOCK_KEY` becomes `0x7261_7461_6368_6101`, the ASCII of `ratacha` followed by `01`, in the
  same form as the keys of Vault, Sites, Notes and Telegram. No fixed key in the fleet survey equals it.
- The comment states the real guarantee: the key differs from the keys the fleet held on
  2026-12-04, and a test checks that.
- The tenant and blob locks, which use `hashtextextended` keys, do not change.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `archive-schema`: the service does not wait on an advisory lock that another service holds in the
  shared database.

## Impact

- `crates/chatgpt-archive/src/persistence.rs`: the constant and its comment.
- New test `another_services_advisory_lock_does_not_block_the_schema` in `crates/chatgpt-archive/tests/persistence_schema.rs`.
- No schema, contract, configuration, or provider change. No change in `ratatoskr-platform`.
- During one rollout, an old process of this service and a new one hold different keys, so they do
  not exclude each other. This matters only on an empty database, where both could try to create
  the schema at the same time. Each application is one transaction, so the loser fails its startup
  and leaves nothing behind; its next start finds the schema present.
