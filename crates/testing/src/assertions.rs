//! Expressive assertions for [`TestResponse`].
//!
//! These are inherent methods implemented in a sibling module so `app.rs` stays
//! focused on the transport. They only use the public accessors of
//! [`TestResponse`].
//!
//! Assertions consume and return the response, so they chain:
//!
//! ```no_run
//! # use rume_testing::TestApp;
//! # async fn example(app: TestApp) {
//! app.get_res("/users/1")
//!     .await
//!     .assert_ok()
//!     .assert_header_contains("content-type", "application/json")
//!     .assert_json(serde_json::json!({ "data": { "name": "Taylor" } }));
//! # }
//! ```

use axum::http::{StatusCode, header};
use serde_json::Value;

use crate::app::TestResponse;

impl TestResponse {
    // ---------------------------------------------------------------------
    // Status
    // ---------------------------------------------------------------------

    /// Asserts `200 OK`.
    pub fn assert_ok(self) -> Self {
        self.assert_status(StatusCode::OK)
    }

    /// Asserts `201 Created`.
    pub fn assert_created(self) -> Self {
        self.assert_status(StatusCode::CREATED)
    }

    /// Asserts `202 Accepted`.
    pub fn assert_accepted(self) -> Self {
        self.assert_status(StatusCode::ACCEPTED)
    }

    /// Asserts `204 No Content`.
    pub fn assert_no_content(self) -> Self {
        self.assert_status(StatusCode::NO_CONTENT)
    }

    /// Asserts any `2xx`.
    pub fn assert_successful(self) -> Self {
        assert!(
            self.status().is_success(),
            "expected a 2xx status, got {} with body: {}",
            self.status(),
            self.text_lossy()
        );
        self
    }

    /// Asserts any `4xx`.
    pub fn assert_client_error(self) -> Self {
        assert!(
            self.status().is_client_error(),
            "expected a 4xx status, got {} with body: {}",
            self.status(),
            self.text_lossy()
        );
        self
    }

    /// Asserts any `5xx`.
    pub fn assert_server_error(self) -> Self {
        assert!(
            self.status().is_server_error(),
            "expected a 5xx status, got {} with body: {}",
            self.status(),
            self.text_lossy()
        );
        self
    }

    /// Asserts any redirect.
    pub fn assert_redirect(self) -> Self {
        assert!(
            self.status().is_redirection(),
            "expected a redirect, got {} with body: {}",
            self.status(),
            self.text_lossy()
        );
        self
    }

    /// Asserts `400 Bad Request`.
    pub fn assert_bad_request(self) -> Self {
        self.assert_status(StatusCode::BAD_REQUEST)
    }

    /// Asserts `401 Unauthorized`.
    pub fn assert_unauthorized(self) -> Self {
        self.assert_status(StatusCode::UNAUTHORIZED)
    }

    /// Asserts `403 Forbidden`.
    pub fn assert_forbidden(self) -> Self {
        self.assert_status(StatusCode::FORBIDDEN)
    }

    /// Asserts `404 Not Found`.
    pub fn assert_not_found(self) -> Self {
        self.assert_status(StatusCode::NOT_FOUND)
    }

    /// Asserts `422 Unprocessable Entity`.
    pub fn assert_unprocessable(self) -> Self {
        self.assert_status(StatusCode::UNPROCESSABLE_ENTITY)
    }

    /// Asserts `429 Too Many Requests`.
    pub fn assert_too_many_requests(self) -> Self {
        self.assert_status(StatusCode::TOO_MANY_REQUESTS)
    }

    // ---------------------------------------------------------------------
    // Headers
    // ---------------------------------------------------------------------

    /// Asserts a header exists and contains `needle`.
    pub fn assert_header_contains(self, name: &str, needle: &str) -> Self {
        let value = self
            .headers()
            .get(name)
            .unwrap_or_else(|| panic!("header '{name}' not found in response"))
            .to_str()
            .expect("valid utf-8 header value");
        assert!(
            value.contains(needle),
            "expected header '{name}' to contain '{needle}', got '{value}'"
        );
        self
    }

    /// Asserts a header exists.
    pub fn assert_header_present(self, name: &str) -> Self {
        assert!(
            self.headers().contains_key(name),
            "expected header '{name}' to be present; headers: {:?}",
            self.headers()
        );
        self
    }

    /// Asserts a header is absent.
    pub fn assert_header_missing(self, name: &str) -> Self {
        assert!(
            !self.headers().contains_key(name),
            "expected header '{name}' to be absent, got {:?}",
            self.headers().get(name)
        );
        self
    }

    // ---------------------------------------------------------------------
    // Redirects and content
    // ---------------------------------------------------------------------

    /// Asserts the `location` header equals `expected`.
    pub fn assert_redirect_to(self, expected: &str) -> Self {
        self.assert_redirect()
            .assert_header(header::LOCATION.as_str(), expected)
    }

    /// Asserts the `location` header contains `needle`.
    pub fn assert_redirect_contains(self, needle: &str) -> Self {
        self.assert_redirect()
            .assert_header_contains(header::LOCATION.as_str(), needle)
    }

    /// Asserts the body contains `needle`.
    pub fn assert_see(self, needle: &str) -> Self {
        assert!(
            self.text_lossy().contains(needle),
            "expected body to contain {needle:?}, got: {}",
            self.text_lossy()
        );
        self
    }

    /// Asserts the body does not contain `needle`.
    pub fn assert_dont_see(self, needle: &str) -> Self {
        assert!(
            !self.text_lossy().contains(needle),
            "expected body not to contain {needle:?}, got: {}",
            self.text_lossy()
        );
        self
    }

    /// Asserts each string appears in order in the body.
    pub fn assert_see_in_order(self, needles: &[&str]) -> Self {
        let body = self.text_lossy();
        let mut rest: &str = &body;
        for needle in needles {
            let Some(index) = rest.find(needle) else {
                panic!("expected body to contain {needle:?} in order; body: {body}");
            };
            rest = &rest[index + needle.len()..];
        }
        self
    }

    // ---------------------------------------------------------------------
    // JSON
    // ---------------------------------------------------------------------

    /// Asserts the JSON body contains `expected` as a partial match from the root.
    ///
    /// Objects may omit keys, and arrays compare element-wise from index 0.
    pub fn assert_json(self, expected: Value) -> Self {
        let actual = self.json_body();
        assert!(
            json_subset(&actual, &expected),
            "expected JSON to contain:\n{}\nactual:\n{}",
            pretty(&expected),
            pretty(&actual)
        );
        self
    }

    /// Asserts the JSON body equals `expected` exactly.
    pub fn assert_exact_json(self, expected: Value) -> Self {
        let actual = self.json_body();
        assert_eq!(
            actual,
            expected,
            "expected exact JSON:\n{}\nactual:\n{}",
            pretty(&expected),
            pretty(&actual)
        );
        self
    }

    /// Asserts `expected` appears somewhere in the JSON body as a partial match.
    pub fn assert_json_fragment(self, expected: Value) -> Self {
        let actual = self.json_body();
        assert!(
            json_fragment(&actual, &expected),
            "expected JSON to contain fragment:\n{}\nactual:\n{}",
            pretty(&expected),
            pretty(&actual)
        );
        self
    }

    /// Asserts `unexpected` does not appear anywhere in the JSON body.
    pub fn assert_json_missing(self, unexpected: Value) -> Self {
        let actual = self.json_body();
        assert!(
            !json_fragment(&actual, &unexpected),
            "expected JSON not to contain fragment:\n{}\nactual:\n{}",
            pretty(&unexpected),
            pretty(&actual)
        );
        self
    }

    // ---------------------------------------------------------------------
    // RFC 9457 problem details
    // ---------------------------------------------------------------------

    /// Asserts the response is RFC 9457 problem JSON with the standard fields.
    pub fn assert_problem_details(self) -> Self {
        let this =
            self.assert_header_contains(header::CONTENT_TYPE.as_str(), "application/problem+json");

        let body = this.json_body();
        let object = body
            .as_object()
            .unwrap_or_else(|| panic!("problem details must be a JSON object, got: {body}"));

        for field in ["type", "title", "status", "detail", "code"] {
            assert!(
                object.get(field).is_some(),
                "problem details missing '{field}': {body}"
            );
        }

        assert_eq!(
            object.get("status").and_then(Value::as_u64),
            Some(this.status().as_u16() as u64),
            "problem details status must match the HTTP status {}: {body}",
            this.status()
        );
        for field in ["type", "title", "detail", "code"] {
            assert!(
                object
                    .get(field)
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.is_empty()),
                "problem details '{field}' must be a non-empty string: {body}"
            );
        }
        // Why: `request_id` is optional and omitted when absent (RFC 9457 §3.1);
        // a literal `null` is not a valid identifier and must not pass.
        if let Some(request_id) = object.get("request_id").filter(|value| !value.is_null()) {
            assert!(
                request_id.as_str().is_some_and(|value| !value.is_empty()),
                "problem details request_id must be a non-empty string when present: {body}"
            );
        }

        this
    }

    /// Asserts the problem details `status` field.
    pub fn assert_problem_status(self, status: u16) -> Self {
        let body = self.json_body();
        assert_eq!(
            body.get("status").and_then(Value::as_u64),
            Some(u64::from(status)),
            "expected problem status {status}, got: {body}"
        );
        self
    }

    /// Asserts the problem details `title` field.
    pub fn assert_problem_title(self, title: &str) -> Self {
        let body = self.json_body();
        assert_eq!(
            body.get("title").and_then(Value::as_str),
            Some(title),
            "expected problem title {title:?}, got: {body}"
        );
        self
    }

    /// Asserts the problem details `code` field.
    pub fn assert_problem_code(self, code: &str) -> Self {
        let body = self.json_body();
        assert_eq!(
            body.get("code").and_then(Value::as_str),
            Some(code),
            "expected problem code {code:?}, got: {body}"
        );
        self
    }

    /// Asserts a validation error is reported for `field`.
    pub fn assert_validation_error(self, field: &str) -> Self {
        let body = self.json_body();
        let details = validation_details(&body);
        assert!(
            details
                .iter()
                .any(|detail| detail.get("field").and_then(Value::as_str) == Some(field)),
            "expected a validation error for field {field:?}, got: {body}"
        );
        self
    }

    /// Asserts a validation error for `field` whose message contains `needle`.
    pub fn assert_validation_error_contains(self, field: &str, needle: &str) -> Self {
        let body = self.json_body();
        let details = validation_details(&body);
        assert!(
            details.iter().any(|detail| {
                detail.get("field").and_then(Value::as_str) == Some(field)
                    && detail
                        .get("message")
                        .and_then(Value::as_str)
                        .is_some_and(|message| message.contains(needle))
            }),
            "expected a validation error for field {field:?} containing {needle:?}, got: {body}"
        );
        self
    }

    /// Asserts a GraphQL response has no `errors` (absent or an empty array).
    pub fn assert_graphql_no_errors(self) -> Self {
        let body = self.json_body();
        let errors = body.get("errors");
        assert!(
            errors.is_none_or(|errors| errors.as_array().is_some_and(Vec::is_empty)),
            "GraphQL response contains errors: {body}"
        );
        self
    }

    /// Asserts the response does not leak internal diagnostics.
    pub fn assert_no_internal_leak(self) -> Self {
        const MARKERS: &[&str] = &[
            "panicked at",
            "backtrace",
            "internalsource",
            "sqlx::error",
            "postgres://",
            "postgresql://",
            "mysql://",
            "redis://",
            "rediss://",
            "amqp://",
            "amqps://",
            "nats://",
            "sqlite://",
            "thread '",
            ".rs:",
            "tokio::",
            "hyper::",
            "tonic::",
            "password=",
            "secret=",
            "-----begin",
        ];

        let body = self.text_lossy().to_ascii_lowercase();
        for marker in MARKERS {
            assert!(
                !body.contains(marker),
                "response leaks internal diagnostic marker {marker:?}: {}",
                self.text_lossy()
            );
        }
        self
    }

    fn json_body(&self) -> Value {
        serde_json::from_slice(self.bytes()).unwrap_or_else(|err| {
            panic!(
                "response body is not valid JSON: {err}\nbody was: {}",
                self.text_lossy()
            )
        })
    }
}

/// Returns the `details` array of a problem-details body, panicking when absent.
fn validation_details(body: &Value) -> &[Value] {
    body.get("details")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_else(|| panic!("problem details missing a 'details' array: {body}"))
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

/// Partial match: every key in `expected` exists in `actual` with a matching
/// value; arrays compare element-wise from index 0.
fn json_subset(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::Object(actual), Value::Object(expected)) => {
            expected.iter().all(|(key, expected)| {
                actual
                    .get(key)
                    .is_some_and(|actual| json_subset(actual, expected))
            })
        }
        (Value::Array(actual), Value::Array(expected)) => {
            expected.len() <= actual.len()
                && expected
                    .iter()
                    .zip(actual)
                    .all(|(expected, actual)| json_subset(actual, expected))
        }
        _ => actual == expected,
    }
}

/// True when `expected` matches `actual` at this node or anywhere below it.
fn json_fragment(actual: &Value, expected: &Value) -> bool {
    if json_subset(actual, expected) {
        return true;
    }
    match actual {
        Value::Object(map) => map.values().any(|value| json_fragment(value, expected)),
        Value::Array(items) => items.iter().any(|value| json_fragment(value, expected)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use axum::Json;
    use axum::http::header;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use serde_json::json;

    use crate::app::TestApp;

    async fn user() -> Json<serde_json::Value> {
        Json(json!({
            "data": { "id": 1, "name": "Taylor", "email": "taylor@example.com" },
            "meta": { "total": 1 }
        }))
    }

    async fn problem() -> impl IntoResponse {
        (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            [(header::CONTENT_TYPE, "application/problem+json")],
            r#"{"type":"about:blank","title":"Validation failed","status":422,"detail":"email is invalid","code":"validation_failed","request_id":"req-1"}"#,
        )
    }

    async fn leak() -> impl IntoResponse {
        (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "panicked at src/secret.rs:1:1",
        )
    }

    async fn missing() -> rume_foundation::error::AppError {
        rume_foundation::error::AppError::not_found("widget 7 does not exist")
    }

    async fn invalid() -> rume_foundation::error::AppError {
        rume_foundation::error::AppError::Validation {
            details: vec![rume_foundation::error::ValidationErrorDetail {
                field: "email".into(),
                message: "email is invalid".into(),
            }],
        }
    }

    fn error_app(with_observability: bool) -> TestApp {
        let router = axum::Router::new()
            .route("/missing", get(missing))
            .route("/invalid", get(invalid));
        let router = if with_observability {
            router.layer(rume_observability::ObservabilityLayer::new())
        } else {
            router
        };
        TestApp::new(router)
    }

    fn app() -> TestApp {
        TestApp::new(
            axum::Router::new()
                .route("/user", get(user))
                .route("/problem", get(problem))
                .route("/leak", get(leak)),
        )
    }

    #[tokio::test]
    async fn json_assertions_cover_partial_exact_fragment_and_missing() {
        app()
            .client()
            .get("/user")
            .await
            .assert_ok()
            .assert_json(json!({ "data": { "name": "Taylor" } }))
            .assert_json_fragment(json!({ "total": 1 }))
            .assert_json_missing(json!({ "password": "..." }));
    }

    #[tokio::test]
    async fn problem_details_assertions_validate_the_contract() {
        app()
            .client()
            .get("/problem")
            .await
            .assert_unprocessable()
            .assert_problem_details()
            .assert_problem_status(422)
            .assert_problem_title("Validation failed")
            .assert_problem_code("validation_failed");
    }

    #[tokio::test]
    async fn problem_details_pass_for_real_app_errors_with_and_without_observability() {
        for with_observability in [false, true] {
            error_app(with_observability)
                .client()
                .get("/missing")
                .await
                .assert_not_found()
                .assert_problem_details();

            error_app(with_observability)
                .client()
                .get("/invalid")
                .await
                .assert_unprocessable()
                .assert_problem_details()
                .assert_validation_error("email")
                .assert_validation_error_contains("email", "invalid");
        }
    }

    #[tokio::test]
    #[should_panic(expected = "leaks internal diagnostic marker")]
    async fn no_internal_leak_rejects_backtraces() {
        app().client().get("/leak").await.assert_no_internal_leak();
    }

    #[test]
    #[should_panic(expected = "expected exact JSON")]
    fn exact_json_rejects_extra_keys() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            app()
                .client()
                .get("/user")
                .await
                .assert_exact_json(json!({ "data": { "id": 1 } }));
        });
    }
}
