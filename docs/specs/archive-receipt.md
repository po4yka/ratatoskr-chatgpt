# Archive receipt

How the service takes in a ChatGPT export: over HTTP, as a stream, with the raw bytes stored before anything reads them.

## Listener

- The receipt has its own loopback listener, `RATATOSKR__RECEIPT__LISTEN_ADDRESS` (default `127.0.0.1:8096`). It exists only while a database and a staging root are configured.
- It serves only `POST /v1/ai-archives/receipt`, `POST /exports`, `GET /v1/capabilities` and the [read routes](read-routes.md). The operator listener answers `404` for these, and the receipt listener answers `404` for `/metrics`, `/health/*` and `/version`.
- `GET /v1/capabilities` needs no header and no claim. It answers `200`, `application/json`, `cache-control: no-store` and `{"service":"chatgpt","capabilities":["ai_archive.receipt"]}`.
- Every non-2xx answer of these routes, also `405` for a wrong method, is an [error envelope](error-reporting.md).

Tests: `services/chatgpt-archive/tests/boot.rs`, `crates/chatgpt-archive/tests/receipt_http.rs`.

## `POST /exports` with a tenant token

- A bearer token from `RATATOSKR__RECEIPT__TENANT_TOKENS` names exactly one archive account. It is checked before any byte of the body is read.
- A missing, malformed or unknown token gets the same `401` `chatgpt.auth.unauthenticated`, so the answer tells nothing about tenants. No row and no object is left.
- The header `x-ratatoskr-acquisition` is required: `consumer_export`, `edu_export`, `compliance_log` or `manual_capture`.
- `Content-Type` must be a parsable `type/subtype`, and it becomes the media type of the blob.
- A missing or unknown mode or media type gets `400` `chatgpt.request.invalid`, and nothing is stored.
- The answer is JSON with `outcome`, `export_id`, `sha256_hex` and `byte_length`: `201` with `stored` for new content, `200` with `duplicate` and the existing export id otherwise.

Tests: `crates/chatgpt-archive/tests/receipt_auth.rs`, `crates/chatgpt-archive/tests/receipt_http.rs`.

## `POST /v1/ai-archives/receipt` from Platform

Edge calls this route with claim headers. The contract crate names them: the user, device, correlation and operation ids, and the digest and size of the archive.

The device claim is absent when the user sent the archive from a browser session and not from the export agent. It must be a UUID when it is there. The service does not store it, and it never decides whose archive it is: only the user claim does.

The checks run in this order.

| Condition | Answer |
|---|---|
| an `Authorization` header is present, a claim is malformed, or a claim other than the device is missing | `401` `chatgpt.auth.unauthenticated` |
| the claims are valid but the user is not in `RATATOSKR__RECEIPT__PLATFORM_ACCOUNTS` | `403` `chatgpt.account.unmapped`, `retryable` false, "This user is not set up for archive import." |
| `Content-Type` is not the literal `application/zip`; a parameter or another letter case is also refused | `400` `chatgpt.request.invalid` |
| the received bytes do not have the claimed digest | `400` `chatgpt.request.invalid`, before anything is published |
| stored or duplicate | `202` with an empty body |

- The acquisition mode is always `consumer_export`.
- The operation is bound to the raw archive in the transaction that stores the export and its import work. Storing raw bytes queues no [operation report](platform-operation-report.md), so after a crash the same import work is still pending.
- Every refusal with 400, 401, 403, 405 or 413 logs exactly one WARN line with a closed class. The line never holds a header value, a path or a body byte.

Tests: `crates/chatgpt-archive/tests/receipt_http.rs`, `crates/chatgpt-archive/tests/receipt_receiver.rs`.

## Streaming and size

- The body is hashed with SHA-256 and written to isolated staging as it arrives. Memory use does not grow with the archive. The recorded digest and length are those of the received bytes.
- `RATATOSKR__LIMITS__MAX_ARCHIVE_BYTES` caps the declared size and the running total. The declared size is `Content-Length` on `POST /exports` and the size claim on the Platform route. Both cases answer `413` `chatgpt.request.too_large`. A declared oversize is refused before the body is read. An overrun stops the transfer at the cap.
- A stream that ends with an error, or with another number of bytes than declared, answers `500`.
- After each of these failures, and after a digest mismatch, the import run is `failed` and stays queryable. There is no export row and no object.

Tests: `crates/chatgpt-archive/tests/receipt_receiver.rs`.

## Stored evidence and duplicates

- A stored receipt has published its bytes in the [BlobStore](blob-storage.md). The export row holds the blob reference, digest, length, acquisition mode and receive time.
- A duplicate is the same digest in the same account. It adds no export row and never touches the original evidence.
- Two accounts can hold equal bytes. Each has its own export, and they share one object.
- A duplicate from Platform reuses the archive and its import result and binds the new operation to them, so every operation gets its own report. When that import ended without a result it gets a [new import](import-state.md#an-archive-that-is-sent-again) instead.
- Bytes that the store lost are stored again by a duplicate.

Tests: `crates/chatgpt-archive/tests/receipt_repository_pg.rs`, `crates/chatgpt-archive/tests/receipt_receiver.rs`.
