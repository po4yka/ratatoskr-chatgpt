# Error reporting

What a client of the receipt listener sees when a request fails.

## Envelope

Every classified failure is `application/json` in the fleet `ErrorEnvelope` shape: a stable code, a message that is safe to show, and a `retryable` flag. One function in `crates/chatgpt-archive/src/fault.rs` builds it. The status and the code come from a fixed table.

| Status | Code | When |
|---|---|---|
| 400 | `chatgpt.request.invalid` | a missing or invalid header, parameter, cursor or media type, or a digest that does not match |
| 400 | `chatgpt.library.invalid_request` | the body of a [restatement](archive-fact-projection.md#restatement) is not valid |
| 401 | `chatgpt.auth.unauthenticated` | missing or bad credentials or claims |
| 403 | `chatgpt.account.unmapped` | the Platform user has no archive account |
| 404 | `chatgpt.conversation.not_found`, `chatgpt.message_part.not_found`, `chatgpt.project.not_found`, `chatgpt.import.not_found` | a [read route](read-routes.md) names an absent object or one of another user |
| 404 | `chatgpt.library.source_not_found` | a [restatement](archive-fact-projection.md#restatement) names an absent source or one of another user |
| 404 | `chatgpt.route.not_found` | an unknown path below `/v1/chatgpt` |
| 405 | `chatgpt.request.method_not_allowed` | the route does not accept the method |
| 413 | `chatgpt.request.too_large` | the archive is over the size limit |
| 500 | `chatgpt.server.internal` | anything else |
| 503 | `chatgpt.archive.unavailable` | the database did not answer a read route or a restatement |

- `retryable` is `true` for `503` only.
- An unknown path outside `/v1/chatgpt` gets a bare `404` without a body.
- The operator listener has no error envelope.

## Internal failures

- The response is the fixed text "An internal failure prevented the request from completing." The body never holds the source chain, the subsystem or a provider message.
- The service logs the failure once, with its subsystem and source chain.
- A response layer that turns a panic into a plain-text `500` with fixed text, so that the process keeps serving, is implemented and tested. Planned: the served routers do not use it yet.

Tests: `crates/chatgpt-archive/tests/error_reporting.rs`, `crates/chatgpt-archive/tests/receipt_http.rs`.
