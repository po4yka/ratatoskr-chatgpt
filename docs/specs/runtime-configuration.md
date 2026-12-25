# Runtime configuration

All settings come from environment variables with the prefix `RATATOSKR__`. A double underscore separates the levels. They are read once, before any listener starts.

## Loading

- The key set is closed: every key is a typed field in `crates/chatgpt-archive/src/config.rs`. An unknown key under the prefix or a value that is not Unicode is a violation.
- All violations are reported together. Each names the key and the rule, and never the value.
- `check-config` loads the settings, opens nothing and prints them. It is the first step of the [unit](deployment.md).
- The service, `check-config` and `portable-export` exit 78 on a violation. The other commands exit 2.
- Secrets never appear in a log, an error or debug output. They render as `[REDACTED]`.

## Keys

The names below stand after `RATATOSKR__`. A key without a default is optional unless the rule says otherwise.

| Key | Default | Rule |
|---|---|---|
| `ADMIN__LISTEN_ADDRESS` | `127.0.0.1:9085` | loopback address with a port |
| `RECEIPT__LISTEN_ADDRESS` | `127.0.0.1:8096` | loopback, and not the operator address |
| `RECEIPT__TENANT_TOKENS` | none | secret; comma-separated `<token>=<external-ref>`; one violation per malformed entry |
| `RECEIPT__PLATFORM_ACCOUNTS` | none | comma-separated `<platform user uuid>=<external-ref>`; each user and each reference at most once, because two users of one account would read the archive of each other |
| `RECEIPT__MAX_EVENT_BYTES` | 8000000 | 65536 to 8388608 |
| `RECEIPT__EVENT_BUS_URL` | none | secret; `nats://` or `tls://`; required with Platform accounts |
| `RECEIPT__EVENT_BUS_NKEY_SEED_PATH` | none | absolute path; required with a bus URL or Platform accounts |
| `TOMBSTONE__RESEND_AFTER_SECONDS` | 600 | 30 to 86400 |
| `TOMBSTONE__RESEND_CAP_SECONDS` | 21600 | from the interval above to 604800 |
| `STORAGE__BLOB_ROOT` | none | required; absolute path |
| `STORAGE__DATABASE_URL` | none | secret; PostgreSQL URL |
| `STORAGE__RECEIPT_STAGING_ROOT` | none | absolute path |
| `TELEMETRY__LOG_FILTER` | `info` | not empty |
| `LIMITS__DATABASE_CONNECTIONS` | 8 | positive integer, like every limit below |
| `LIMITS__DATABASE_ACQUIRE_TIMEOUT_MS` | 5000 | |
| `LIMITS__SHUTDOWN_TIMEOUT_MS` | 10000 | |
| `LIMITS__MAX_ARCHIVE_BYTES` | 17179869184 (16 GiB) | size of an uploaded archive |
| `LIMITS__MAX_ARCHIVE_ENTRIES` | 10000 | entries in one archive |
| `LIMITS__MAX_ARCHIVE_ENTRY_BYTES` | 2147483648 (2 GiB) | one entry, decompressed |
| `LIMITS__MAX_ARCHIVE_DECOMPRESSED_BYTES` | 34359738368 (32 GiB) | all entries, decompressed |
| `LIMITS__MAX_ARCHIVE_COMPRESSION_RATIO` | 100 | per entry |
| `LIMITS__MAX_RECORD_BYTES` | 104857600 (100 MiB) | one conversation of an export; a larger one is skipped and reported |

## What a missing key turns off

- Without a database URL or a staging root the service starts and serves the operator listener. The receipt listener does not exist.
- Without an event bus URL nothing is published. The publisher always authenticates with the NKey seed and never connects anonymously.
- The seed file itself is not read at start. When it cannot be read, the outbox rows stay pending and readiness fails at the checks `outbox` and `bus`, as [health-and-telemetry.md](health-and-telemetry.md) describes. The same happens when the broker refuses the subject, until a later pass succeeds.

## Shipped example

`deploy/systemd/chatgpt.conf.example` loads through `Config::from_environment`. It sets both addresses, the database URL, the blob and staging roots, the Platform account mapping, the bus URL and the seed path. Its role, database and port are those of `deploy/postgres/role.sql`: `ratatoskr_chatgpt` on `ratatoskr`, port 5432.

Tests: `crates/chatgpt-archive/tests/config.rs`, `services/chatgpt-archive/tests/boot.rs`.
