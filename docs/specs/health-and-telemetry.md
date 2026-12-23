# Health and telemetry

What the operator listener (`RATATOSKR__ADMIN__LISTEN_ADDRESS`) reports about the process. Every answer of this listener, also a `404`, carries `Cache-Control: no-store`.

## Endpoints

| Route | Answer |
|---|---|
| `GET /health/live` | `200` with `state` `"live"` and the role; asks no dependency, so it also answers without a database |
| `GET /health/ready` | `200` with `state` `"ready"` when every check passes, otherwise `503` with `"not_ready"` |
| `GET /version` | the service name, role, crate version, Git revision (`unknown` when the build did not set it) and Rust version |
| `GET /metrics` | Prometheus text |

`checks` in the readiness body lists every check by name with the state `ok` or `failed`.

| Check | Present when | Passes when |
|---|---|---|
| `database` | a database is configured | a real query succeeds |
| `initial_import_worker` | the receipt is mounted | the last import pass succeeded |
| `operation_report_publisher` | the event bus is configured | the last publish pass succeeded |
| `deletion_ack_consumer` | the event bus is configured | the durable consumer is as expected |

A background check starts as failed until its first good pass. An outage of Knowledge does not make the service unready.

## Lifecycle

- Start order: configuration, telemetry, blob root, database and schema, then both listeners. Nothing is served before both listeners are bound.
- `SIGTERM` or `SIGINT` stops new work and drains requests. Each background task gets `RATATOSKR__LIMITS__SHUTDOWN_TIMEOUT_MS` to stop.
- An outbox row that can never be published, or an acknowledgement consumer that stops, ends the process with a failure.

## Telemetry

- Logs are JSON lines on stdout and nothing else is written there. `RATATOSKR__TELEMETRY__LOG_FILTER` sets the filter.
- `chatgpt_build_info` names the running build. The counters `chatgpt_archive_import_passes_total` and `chatgpt_archive_operation_report_publications_total` count failed passes under `outcome="failed"`.

Tests: `crates/chatgpt-archive/tests/admin_routes.rs`, `services/chatgpt-archive/tests/boot.rs`.
