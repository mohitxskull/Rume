---
title: Errors
description: AppError variants, HTTP status mapping, and RFC 9457 Problem Details responses.
tags: [errors, problem-details, rfc-9457, apperror, http]
crate: rume-foundation
capability: errors
version: 0.1
summary: AppError is the single error type for Rume handlers and implements IntoResponse as RFC 9457 Problem Details with the application/problem+json media type. Variants map to 400, 401, 403, 404, 409, 422, or 500, and internal errors are redacted for clients while the diagnostic detail goes to server logs.
---

# Errors

`AppError` is the shared error type for handlers and HTTP-facing code. It
implements `IntoResponse` and renders RFC 9457 Problem Details with
`Content-Type: application/problem+json`.

## Variants and status codes

| Variant | Status |
|---|---|
| `NotFound` | 404 |
| `NotFoundWithDetail { message }` | 404 |
| `BadRequest { code, message }` | 400 |
| `Unauthorized` | 401 |
| `Forbidden` | 403 |
| `Validation { details }` | 422 |
| `Conflict { code, message }` | 409 |
| `Internal { source, request_id }` | 500 |
| `Public { status, code, message }` | as given |

## Returning errors

```rust
use rume::AppError;

async fn show(id: i64) -> Result<String, AppError> {
    if id <= 0 {
        return Err(AppError::bad_request("id must be positive"));
    }
    Err(AppError::not_found(format!("user {id}")))
}
```

Constructors: `AppError::bad_request`, `not_found`, `conflict`, and `internal`.
Use `AppError::Public` when the message is intentionally client-facing.

## Internal errors

```rust
match db.query_scalar("SELECT 1").await {
    Ok(value) => Ok(value),
    Err(err) => {
        tracing::error!(error = %err, "database probe failed");
        Err(AppError::internal("database probe failed"))
    }
}
```

`Internal` never echoes its source to clients. In development the response may
include diagnostic context; in production it is opaque. Always log the real
error with `tracing::error!` and pass a static message to `internal`.

## Problem Details shape

Responses include the standard `type`, `title`, `status`, and `detail` fields,
plus optional `instance`, `request_id`, and validation `details`. `request_id`
correlates the response with server logs (`X-Request-Id`).

## Related

- [Routing](../guides/routing.md)
- [Observability](../guides/observability.md)
