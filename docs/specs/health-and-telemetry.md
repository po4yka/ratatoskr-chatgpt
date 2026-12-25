# Health and telemetry

What the operator listener (`RATATOSKR__ADMIN__LISTEN_ADDRESS`) reports about the process. Every answer of this listener, also a `404`, carries `Cache-Control: no-store`.

## Endpoints

| Route | Answer |
|---|---|
| `GET /health/live` | `200` with `state` `"live"` and the role; asks no dependency, so it also answers without a database |
| `GET /health/ready` | `200` with `state` `"ready"` when every check passes, otherwise `503` with `"not_ready"` |
| `GET /version` | the service name, role, crate version, Git revision (`unknown` when the build did not set it) and Rust version |
| `GET /metrics` | Prometheus text |

`checks` in the readiness body lists every check, sorted by name, with the state `pass` or `fail`. A check that fails has a fixed `reason` and never the text of an error. The route reads what the tasks reported and opens no connection.

| Check | Present when | Passes while | Reasons of its own |
|---|---|---|---|
| `startup` | always | both listeners are bound and the tasks are started | `startup_incomplete` |
| `drain` | always | no shutdown began | `shutdown_requested` |
| `blob_store` | always | the last probe could write; one runs every 5 seconds | `not_writable` |
| `database` | a database is configured | the last probe answered; one runs every 5 seconds | `unreachable` |
| `initial_import_worker` | the receipt is mounted | the last import pass succeeded | `import_failed` |
| `blob_sweep` | a database is configured | the task runs; a failed pass is logged and changes nothing | |
| `outbox` | the event bus is configured | the last pass that needed the broker published | `publish_failed` |
| `bus` | the event bus is configured | the first connection of the consumers was made | `disconnected` |
| `ratatoskr_chatgpt_deletion_acks` | the first connection was made | the consumer reads its durable | `message_overdue` |
| `ratatoskr_chatgpt_operation_cancels` | the first connection was made | the consumer reads its durable | `message_overdue` |

Every task can also be `starting`, `restarting` or `stopped`. An outage of Knowledge, an unanswered tombstone and an undeliverable row do not make the service unready.

## Tasks

- `ratatoskr-service-runtime` supervises the tasks. One that fails, returns or panics is logged and starts again after 1 second, then after twice as long each time, up to 30 seconds. The process goes on, and readiness fails meanwhile.
- So a missing or changed durable, a lost broker and an outbox row that can never be published make the service not ready and do not end it. It is ready again when the cause is gone.
- The relay of the outbox is this service's own and not the one of the crate. An erasure needs the stream sequence of every published copy of a fact and waits for a publication in flight, and a tombstone is sent again until Knowledge answers. ADR-0012 of `ratatoskr-contracts` records this.
- `blob_sweep` erases [what no row names](blob-storage.md#blobs-that-no-row-names), at the start and then every 24 hours.
- The relay reads the NKey seed for each new connection of its own. The consumers keep the seed of their first connection, so a rotated seed needs a restart.

## Lifecycle

- Start order: configuration, telemetry, blob root, database and schema, both listeners, then the tasks. Nothing is served before both listeners are bound.
- After `SIGTERM` or `SIGINT` readiness fails at once. The listeners finish the requests in flight, and then the tasks finish their message or their pass. Each of the two steps has `RATATOSKR__LIMITS__SHUTDOWN_TIMEOUT_MS`.
- A running import is dropped. Its rows are one transaction, so none of them stays, and the next start runs it again.
- The process ends with 0, or with 1 when something did not finish in time.

## Telemetry

- Logs are JSON lines on stdout and nothing else is written there. `RATATOSKR__TELEMETRY__LOG_FILTER` sets the filter.
- `chatgpt_build_info` names the running build. The counters `chatgpt_archive_import_passes_total` and `chatgpt_archive_operation_report_publications_total` count failed passes under `outcome="failed"`. `chatgpt_archive_swept_blobs_total` counts the blobs that the [daily pass](blob-storage.md#blobs-that-no-row-names) erased.

Tests: `crates/chatgpt-archive/tests/admin_routes.rs`, `services/chatgpt-archive/tests/boot.rs`, `services/chatgpt-archive/tests/supervision.rs`.
