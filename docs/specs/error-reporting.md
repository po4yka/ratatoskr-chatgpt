# Error reporting

What a client of the receipt listener sees when a request fails.

## Envelope

Every classified failure is `application/json` in the fleet `ErrorEnvelope` shape: a stable code, a message that is safe to show, and a `retryable` flag. One function in `crates/chatgpt-archive/src/fault.rs` builds it. The status and the code come from a fixed table.

| Status | Code | When |
|---|---|---|
| 400 | `chatgpt.request.invalid` | a missing or invalid header or media type, or a digest that does not match |
| 401 | `chatgpt.auth.unauthenticated` | missing or bad credentials or claims |
| 403 | `chatgpt.account.unmapped` | the Platform user has no archive account |
| 404 | `chatgpt.archive.not_found` | reserved; the same answer for an absent archive and another tenant's archive |
| 404 | `chatgpt.route.not_found` | reserved |
| 405 | `chatgpt.request.method_not_allowed` | the route does not accept the method |
| 413 | `chatgpt.request.too_large` | the archive is over the size limit |
| 500 | `chatgpt.server.internal` | anything else |

- `retryable` is `false` for all of them.
- No route returns the two reserved codes today. An unknown path gets a bare `404` without a body.
- The operator listener has no error envelope.

## Internal failures

- The response is the fixed text "An internal failure prevented the request from completing." The body never holds the source chain, the subsystem or a provider message.
- The service logs the failure once, with its subsystem and source chain.
- A response layer that turns a panic into a plain-text `500` with fixed text, so that the process keeps serving, is implemented and tested. Planned: the served routers do not use it yet.

Tests: `crates/chatgpt-archive/tests/error_reporting.rs`, `crates/chatgpt-archive/tests/receipt_http.rs`.
