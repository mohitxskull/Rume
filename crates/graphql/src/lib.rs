//! Optional async-graphql integration with W3C TraceContext and `AppError`
//! extensions for Rume.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod context;
pub mod error;
pub mod router;
pub mod trace;

pub use context::RequestContext;
pub use error::app_error_to_graphql;
pub use router::{GraphQlConfig, graphql_routes_from_builder};
pub use trace::RumeTraceExtension;

#[cfg(test)]
mod tests {
    use async_graphql::{EmptyMutation, EmptySubscription, Object, Schema};
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode, header};
    use rume_foundation::error::AppError;
    use tower::ServiceExt;

    use super::*;

    struct QueryRoot;

    struct NestedNode;

    #[Object]
    impl NestedNode {
        async fn next(&self) -> NestedNode {
            NestedNode
        }

        async fn value(&self) -> &str {
            "leaf"
        }
    }

    #[Object]
    impl QueryRoot {
        async fn hello(&self) -> &str {
            "world"
        }

        async fn node(&self) -> NestedNode {
            NestedNode
        }

        async fn fail(&self) -> async_graphql::Result<&str> {
            Err(app_error_to_graphql(&AppError::not_found("item missing")))
        }
    }

    #[tokio::test]
    async fn graphql_defaults_reject_directive_overload_and_disable_suggestions_without_introspection()
     {
        let app = graphql_routes_from_builder(
            Schema::build(QueryRoot, EmptyMutation, EmptySubscription),
            GraphQlConfig::default(),
        );

        // 33 directives on one field exceeds the default max_directives = 32.
        let directives = " @skip(if: false)".repeat(33);
        let query = format!("{{ hello{directives} }}");
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/graphql")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({ "query": query }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let errors = json["errors"].as_array().expect("directive limit error");
        assert!(
            errors.iter().any(|error| {
                error["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("cannot be greater than"))
            }),
            "query exceeding max_directives must be rejected: {json}"
        );

        // Introspection is disabled by default, so field suggestions are too.
        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/graphql")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"query":"{ hell }"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let message = json["errors"][0]["message"]
            .as_str()
            .expect("unknown field error");
        assert!(
            !message.contains("Did you mean"),
            "suggestions must be disabled with introspection: {message}"
        );

        // Positive control: enabling introspection re-enables suggestions.
        let intro_app = graphql_routes_from_builder(
            Schema::build(QueryRoot, EmptyMutation, EmptySubscription),
            GraphQlConfig::default().with_introspection(true),
        );
        let res = intro_app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/graphql")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"query":"{ hell }"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let message = json["errors"][0]["message"]
            .as_str()
            .expect("unknown field error");
        assert!(
            message.contains("Did you mean"),
            "suggestions should be enabled with introspection: {message}"
        );
    }

    #[tokio::test]
    async fn graphql_router_executes_query_and_maps_app_error_extensions() {
        let builder = Schema::build(QueryRoot, EmptyMutation, EmptySubscription)
            .extension(RumeTraceExtension);

        let app = graphql_routes_from_builder(builder, GraphQlConfig::default());

        // 1. Successful query
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/graphql")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"query":"{ hello }"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["data"]["hello"], "world");

        // 2. Erroring resolver maps AppError into GraphQL extensions
        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/graphql")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"query":"{ fail }"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["errors"][0]["extensions"]["code"], "NOT_FOUND");
        assert_eq!(json["errors"][0]["extensions"]["status"], 404);
    }

    #[tokio::test]
    async fn graphql_routes_from_builder_enforces_max_depth_and_max_complexity() {
        let depth_config = GraphQlConfig::default()
            .with_max_depth(Some(2))
            .with_max_complexity(None);
        let depth_app = graphql_routes_from_builder(
            Schema::build(QueryRoot, EmptyMutation, EmptySubscription),
            depth_config,
        );

        // Depth 3 exceeds max_depth = 2
        let res = depth_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/graphql")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"query":"{ node { next { value } } }"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(
            json["errors"].as_array().is_some_and(|e| !e.is_empty()),
            "query exceeding max_depth must be rejected: {json}"
        );

        // Depth 2 is within max_depth = 2
        let res = depth_app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/graphql")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"query":"{ node { value } }"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["data"]["node"]["value"], "leaf");

        // Complexity 3 exceeds max_complexity = 2
        let complexity_config = GraphQlConfig::default()
            .with_max_depth(None)
            .with_max_complexity(Some(2));
        let complexity_app = graphql_routes_from_builder(
            Schema::build(QueryRoot, EmptyMutation, EmptySubscription),
            complexity_config,
        );
        let res = complexity_app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/graphql")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"query":"{ a: hello b: hello c: hello }"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(
            json["errors"].as_array().is_some_and(|e| !e.is_empty()),
            "query exceeding max_complexity must be rejected: {json}"
        );
    }

    #[tokio::test]
    async fn graphql_forwards_extensions_disables_introspection_by_default_and_preserves_validation_details()
     {
        use async_graphql::Context;
        use rume_foundation::RequestId;
        use rume_foundation::error::ValidationErrorDetail;
        use rume_observability::TraceContext;
        use rume_security::auth::AuthUser;
        use rume_security::tenant::Tenant;

        use crate::RequestContext;

        /// A middleware context type the GraphQL handler has never heard of.
        #[derive(Clone)]
        struct CustomMarker(&'static str);

        struct ContextQuery;

        #[Object]
        impl ContextQuery {
            async fn whoami(&self, ctx: &Context<'_>) -> String {
                let Some(context) = ctx.data_opt::<RequestContext>() else {
                    return "none".to_string();
                };
                let req_id = context
                    .get::<RequestId>()
                    .map(|r| r.as_str().to_string())
                    .unwrap_or_else(|| "none".into());
                let trace_id = context
                    .get::<TraceContext>()
                    .map(|t| t.trace_id().to_string())
                    .unwrap_or_else(|| "none".into());
                let user = context
                    .get::<AuthUser>()
                    .map(|u| u.id)
                    .unwrap_or_else(|| "none".into());
                let tenant = context
                    .get::<Tenant>()
                    .map(|t| t.id)
                    .unwrap_or_else(|| "none".into());
                // Reaching this type needs no allowlist edit in the handler.
                let marker = context.get::<CustomMarker>().map(|m| m.0).unwrap_or("none");
                format!("{req_id}|{trace_id}|{user}|{tenant}|{marker}")
            }

            async fn invalid(&self) -> async_graphql::Result<&str> {
                Err(app_error_to_graphql(&AppError::Validation {
                    details: vec![ValidationErrorDetail {
                        field: "email".into(),
                        message: "must be a valid email".into(),
                    }],
                }))
            }
        }

        // Default config disables introspection.
        let default_app = graphql_routes_from_builder(
            Schema::build(ContextQuery, EmptyMutation, EmptySubscription),
            GraphQlConfig::default(),
        );
        let intro_res = default_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/graphql")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"query":"{ __schema { types { name } } }"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = to_bytes(intro_res.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(
            json["data"]["__schema"].is_null()
                || json["errors"].as_array().is_some_and(|e| !e.is_empty()),
            "introspection must be disabled by default: {json}"
        );

        // Explicit with_introspection(true) enables introspection.
        let intro_enabled_app = graphql_routes_from_builder(
            Schema::build(ContextQuery, EmptyMutation, EmptySubscription),
            GraphQlConfig::default().with_introspection(true),
        );
        let intro_ok = intro_enabled_app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/graphql")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"query":"{ __schema { types { name } } }"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = to_bytes(intro_ok.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(json["data"]["__schema"]["types"].is_array());

        // Forward the whole middleware context: RequestId, TraceContext,
        // AuthUser, Tenant and a type the handler does not know about.
        let tc = TraceContext::generate();
        let mut req = Request::builder()
            .method("POST")
            .uri("/graphql")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"query":"{ whoami }"}"#))
            .unwrap();
        req.extensions_mut().insert(RequestId::from("req-42"));
        req.extensions_mut().insert(tc.clone());
        req.extensions_mut().insert(AuthUser::new("user-99"));
        req.extensions_mut().insert(Tenant::new("tenant-7", "acme"));
        req.extensions_mut().insert(CustomMarker("custom"));

        let res = default_app.clone().oneshot(req).await.unwrap();
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json["data"]["whoami"],
            format!("req-42|{}|user-99|tenant-7|custom", tc.trace_id())
        );

        // Validation error details are preserved in GraphQL error extensions.
        let val_res = default_app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/graphql")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"query":"{ invalid }"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = to_bytes(val_res.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["errors"][0]["extensions"]["code"], "VALIDATION_FAILED");
        assert_eq!(json["errors"][0]["extensions"]["status"], 422);
        assert_eq!(
            json["errors"][0]["extensions"]["details"][0]["field"],
            "email"
        );
        assert_eq!(
            json["errors"][0]["extensions"]["details"][0]["message"],
            "must be a valid email"
        );
    }
}

#[cfg(test)]
mod trace_and_graphiql_tests {
    use async_graphql::{EmptyMutation, EmptySubscription, Object, Schema};
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode, header};
    use tower::ServiceExt;

    use super::*;

    struct TraceQuery;

    #[Object]
    impl TraceQuery {
        async fn trace_id(&self) -> String {
            rume_observability::TraceContext::current()
                .map(|tc| tc.trace_id().to_string())
                .unwrap_or_default()
        }
    }

    #[tokio::test]
    async fn trace_extension_scopes_trace_context_into_resolvers() {
        let app = graphql_routes_from_builder(
            Schema::build(TraceQuery, EmptyMutation, EmptySubscription)
                .extension(RumeTraceExtension),
            GraphQlConfig::default(),
        );

        let tc = rume_observability::TraceContext::generate();
        let mut req = Request::builder()
            .method("POST")
            .uri("/graphql")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"query":"{ traceId }"}"#))
            .unwrap();
        req.extensions_mut().insert(tc.clone());

        let res = app.oneshot(req).await.unwrap();
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json["data"]["traceId"],
            tc.trace_id().to_string(),
            "the resolver must see the request's TraceContext: {json}"
        );
    }

    #[tokio::test]
    async fn graphiql_toggle_controls_the_get_route() {
        let get = |app: axum::Router| async move {
            app.oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/graphql")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
        };

        let disabled = graphql_routes_from_builder(
            Schema::build(TraceQuery, EmptyMutation, EmptySubscription),
            GraphQlConfig::default(),
        );
        assert_eq!(
            get(disabled).await.status(),
            StatusCode::METHOD_NOT_ALLOWED,
            "GraphiQL is off by default"
        );

        let enabled = graphql_routes_from_builder(
            Schema::build(TraceQuery, EmptyMutation, EmptySubscription),
            GraphQlConfig::default().with_graphiql(true),
        );
        let res = get(enabled).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/html; charset=utf-8")
        );
    }
}
