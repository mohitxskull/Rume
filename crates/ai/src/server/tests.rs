use rume_manifest::{ConfigEntry, Manifest, ManifestBuilder, ModuleEntry, ProjectInfo, RouteEntry};
use serde_json::{Value, json};

use crate::protocol::PROTOCOL_VERSION;
use crate::snapshot::ProjectSnapshot;
use crate::tools::{RunTaskArgs, SqlCheckArgs};

use super::*;

struct StubHost;

impl HostTools for StubHost {
    fn sql_check<'a>(&'a self, args: &'a SqlCheckArgs) -> HostFuture<'a> {
        Box::pin(async move {
            Ok(json!({
                "ok": true,
                "path": args.path,
                "dialect": args.dialect,
                "production": args.production,
            }))
        })
    }

    fn doctor(&self) -> HostFuture<'_> {
        Box::pin(async move { Ok(json!({ "all_passed": true, "checks": [] })) })
    }
}

struct FailingHost;

impl HostTools for FailingHost {
    fn sql_check<'a>(&'a self, _args: &'a SqlCheckArgs) -> HostFuture<'a> {
        Box::pin(async move { Err("sql parser exploded".to_string()) })
    }

    fn doctor(&self) -> HostFuture<'_> {
        Box::pin(async move { Err("diagnostics unavailable".to_string()) })
    }
}

#[derive(Default)]
struct RecordingHost {
    calls: std::sync::Arc<std::sync::Mutex<Vec<RunTaskArgs>>>,
}

impl HostTools for RecordingHost {
    fn sql_check<'a>(&'a self, _args: &'a SqlCheckArgs) -> HostFuture<'a> {
        Box::pin(async move { Ok(json!({ "ok": true })) })
    }

    fn doctor(&self) -> HostFuture<'_> {
        Box::pin(async move { Ok(json!({ "all_passed": true })) })
    }

    fn run_task<'a>(&'a self, args: &'a RunTaskArgs) -> HostFuture<'a> {
        Box::pin(async move {
            self.calls.lock().expect("calls lock").push(args.clone());
            Ok(json!({ "task": args.name, "success": true }))
        })
    }
}

fn manifest() -> Manifest {
    ManifestBuilder::new(ProjectInfo::new("test-app"))
        .module(ModuleEntry::new("catalog"))
        .module(
            ModuleEntry::new("orders")
                .depends_on("catalog")
                .with_routes(["orders.index", "orders.create"]),
        )
        .route(
            RouteEntry::new("GET", "/orders")
                .named("orders.index")
                .in_module("orders"),
        )
        .route(
            RouteEntry::new("POST", "/orders")
                .named("orders.create")
                .in_module("orders"),
        )
        .route(
            RouteEntry::new("GET", "/catalog/items")
                .named("catalog.items")
                .in_module("catalog"),
        )
        .config(ConfigEntry::new("database.url").secret().with_source("env"))
        .build()
        .expect("valid manifest")
}

fn server() -> McpServer {
    McpServer::new(ProjectSnapshot::new(manifest()))
}

async fn call(server: &McpServer, method: &str, params: Value) -> Value {
    server
        .handle_value(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params
        }))
        .await
        .expect("request returns a response")
}

fn names(values: &Value, field: &str) -> Vec<String> {
    values
        .as_array()
        .expect("array")
        .iter()
        .map(|value| value[field].as_str().expect("string").to_string())
        .collect()
}

fn tool_text_value(response: &Value) -> Value {
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .expect("tool text");
    serde_json::from_str(text).expect("tool text is JSON")
}

#[tokio::test]
async fn initialize_handshake_negotiates_protocol_and_capabilities() {
    let response = call(
        &server(),
        "initialize",
        json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "test-client", "version": "1.0.0" }
        }),
    )
    .await;

    assert_eq!(response["jsonrpc"], "2.0");
    assert_eq!(response["id"], 1);
    assert_eq!(response["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(response["result"]["serverInfo"]["name"], "rume-mcp");
    assert!(response["result"]["capabilities"]["tools"].is_object());
    assert!(response["result"]["capabilities"]["resources"].is_object());
    assert!(response["result"]["capabilities"]["prompts"].is_object());

    let unknown = call(
        &server(),
        "initialize",
        json!({ "protocolVersion": "1999-01-01" }),
    )
    .await;
    assert_eq!(unknown["result"]["protocolVersion"], PROTOCOL_VERSION);
}

#[tokio::test]
async fn tools_list_is_exactly_the_available_catalog() {
    let response = call(&server(), "tools/list", json!({})).await;
    assert_eq!(
        names(&response["result"]["tools"], "name"),
        ["list_routes", "get_route", "module_graph"]
    );

    let full = McpServer::with_host(
        ProjectSnapshot::new(manifest()).with_openapi(json!({ "openapi": "3.1.0" })),
        Box::new(StubHost),
    );
    let response = call(&full, "tools/list", json!({})).await;
    let catalog = names(&response["result"]["tools"], "name");
    assert_eq!(
        catalog,
        [
            "list_routes",
            "get_route",
            "module_graph",
            "openapi_export",
            "sql_check",
            "doctor"
        ]
    );
    for mutating in [
        "run_task",
        "dlq_replay",
        "workflow_retry",
        "workflow_cancel",
    ] {
        assert!(!catalog.iter().any(|name| name == mutating));
    }

    let allowed = McpServer::with_host(
        ProjectSnapshot::new(manifest()),
        Box::new(RecordingHost::default()),
    )
    .with_mutations(MutationPolicy::read_only().allow(Mutation::RunTask));
    let response = call(&allowed, "tools/list", json!({})).await;
    let catalog = names(&response["result"]["tools"], "name");
    assert!(catalog.iter().any(|name| name == "run_task"));
    for unimplemented in ["dlq_replay", "workflow_retry", "workflow_cancel"] {
        assert!(!catalog.iter().any(|name| name == unimplemented));
    }
}

#[tokio::test]
async fn prompts_list_and_get_embed_manifest_and_conventions() {
    let server = server();
    let response = call(&server, "prompts/list", json!({})).await;
    assert_eq!(
        names(&response["result"]["prompts"], "name"),
        [
            "new-module",
            "new-route",
            "add-migration",
            "write-test",
            "debug-500",
            "review-sql"
        ]
    );
    for prompt in response["result"]["prompts"]
        .as_array()
        .expect("prompts array")
    {
        assert!(prompt["description"].is_string());
        assert!(prompt["arguments"].is_array());
    }

    let response = call(
        &server,
        "prompts/get",
        json!({
            "name": "new-route",
            "arguments": { "module": "orders", "path": "/orders/{id}", "method": "POST" }
        }),
    )
    .await;
    assert_eq!(response["result"]["messages"][0]["role"], "user");
    let text = response["result"]["messages"][0]["content"]["text"]
        .as_str()
        .expect("prompt text");
    assert!(text.contains("orders.index"));
    assert!(text.contains("POST"));
    assert!(text.contains("## Rume conventions"));
    assert!(text.contains("AppError"));
}

#[tokio::test]
async fn prompts_reject_unknown_names_and_invalid_arguments() {
    let server = server();
    for params in [
        json!({}),
        json!({ "name": "nope" }),
        json!({ "name": "new-module" }),
        json!({ "name": "new-module", "arguments": { "name": "" } }),
        json!({ "name": "new-module", "arguments": { "name": "billing", "extra": "x" } }),
        json!({ "name": "new-module", "arguments": { "name": 5 } }),
        json!({ "name": "new-route", "arguments": { "module": "orders", "path": "orders" } }),
        json!({ "name": "new-route", "arguments": { "module": "orders", "path": "/x", "method": "TRACE" } }),
        json!({ "name": "add-migration", "arguments": { "name": "x", "dialect": "oracle" } }),
    ] {
        let response = call(&server, "prompts/get", params.clone()).await;
        assert_eq!(
            response["error"]["code"], -32602,
            "expected invalid params for {params}, got {response}"
        );
        assert!(response["error"]["data"]["help"].is_string());
    }
}

#[tokio::test]
async fn mutating_tools_require_explicit_allow_and_record_arguments() {
    let host = RecordingHost::default();
    let calls = host.calls.clone();
    let server = McpServer::with_host(ProjectSnapshot::new(manifest()), Box::new(host));

    let response = call(&server, "tools/list", json!({})).await;
    assert!(
        !names(&response["result"]["tools"], "name")
            .iter()
            .any(|name| name == "run_task")
    );

    let denied = call(
        &server,
        "tools/call",
        json!({ "name": "run_task", "arguments": { "name": "deploy" } }),
    )
    .await;
    assert_eq!(denied["error"]["code"], -32602);
    assert!(
        denied["error"]["message"]
            .as_str()
            .expect("message")
            .contains("--allow run-task")
    );
    assert!(calls.lock().expect("calls lock").is_empty());

    let host = RecordingHost::default();
    let calls = host.calls.clone();
    let allowed = McpServer::with_host(ProjectSnapshot::new(manifest()), Box::new(host))
        .with_mutations(MutationPolicy::read_only().allow(Mutation::RunTask));
    let response = call(
        &allowed,
        "tools/call",
        json!({ "name": "run_task", "arguments": { "name": "deploy" } }),
    )
    .await;
    assert_eq!(tool_text_value(&response)["task"], "deploy");
    assert_eq!(
        calls.lock().expect("calls lock").as_slice(),
        &[RunTaskArgs {
            name: "deploy".to_string()
        }]
    );

    let bad = call(
        &allowed,
        "tools/call",
        json!({ "name": "run_task", "arguments": { "name": "" } }),
    )
    .await;
    assert_eq!(bad["error"]["code"], -32602);
}

#[test]
fn mutation_policy_parses_repeatable_allow_flags() {
    let policy = MutationPolicy::from_flags(["run-task", "run_task"]).expect("known flags");
    assert!(policy.allows(Mutation::RunTask));
    assert_eq!(policy.allowed().collect::<Vec<_>>(), [Mutation::RunTask]);
    assert!(MutationPolicy::read_only().allowed().next().is_none());
    assert!(MutationPolicy::from_flags(["nope"]).is_err());
}

#[tokio::test]
async fn resources_list_and_read() {
    let with_openapi = McpServer::new(
        ProjectSnapshot::new(manifest()).with_openapi(json!({ "openapi": "3.1.0", "paths": {} })),
    );
    let response = call(&with_openapi, "resources/list", json!({})).await;
    assert_eq!(
        names(&response["result"]["resources"], "uri"),
        [
            "rume://manifest",
            "rume://modules",
            "rume://routes",
            "rume://config",
            "rume://openapi"
        ]
    );

    let routes = call(
        &with_openapi,
        "resources/read",
        json!({ "uri": "rume://routes" }),
    )
    .await;
    assert_eq!(
        routes["result"]["contents"][0]["mimeType"],
        "application/json"
    );
    let routes: Value = serde_json::from_str(
        routes["result"]["contents"][0]["text"]
            .as_str()
            .expect("text"),
    )
    .expect("routes JSON");
    assert_eq!(routes.as_array().expect("array").len(), 3);

    let manifest = call(
        &with_openapi,
        "resources/read",
        json!({ "uri": "rume://manifest" }),
    )
    .await;
    let manifest: Value = serde_json::from_str(
        manifest["result"]["contents"][0]["text"]
            .as_str()
            .expect("text"),
    )
    .expect("manifest JSON");
    assert_eq!(manifest["project"]["name"], "test-app");

    let openapi = call(
        &with_openapi,
        "resources/read",
        json!({ "uri": "rume://openapi" }),
    )
    .await;
    assert!(
        openapi["result"]["contents"][0]["text"]
            .as_str()
            .expect("text")
            .contains("3.1.0")
    );

    let missing = call(
        &with_openapi,
        "resources/read",
        json!({ "uri": "rume://nope" }),
    )
    .await;
    assert_eq!(missing["error"]["code"], -32002);
}

#[tokio::test]
async fn config_resource_never_exposes_secret_values() {
    let server = McpServer::new(ProjectSnapshot::new(manifest()).with_config(json!({
        "database": { "url": "postgres://user:hunter2@localhost/db", "pool_size": 5 },
        "stripe_api_key": "sk_live_secret",
        "app": { "name": "demo" }
    })));
    let response = call(&server, "resources/read", json!({ "uri": "rume://config" })).await;
    let text = response["result"]["contents"][0]["text"]
        .as_str()
        .expect("text");
    assert!(!text.contains("hunter2"));
    assert!(!text.contains("sk_live_secret"));
    assert!(text.contains("[REDACTED]"));
    assert!(text.contains("demo"));
    assert!(text.contains("database.url"));
}

#[tokio::test]
async fn list_routes_filters_by_method_module_and_path() {
    let server = server();
    let all = call(
        &server,
        "tools/call",
        json!({ "name": "list_routes", "arguments": {} }),
    )
    .await;
    assert_eq!(tool_text_value(&all)["count"], 3);

    let by_module = call(
        &server,
        "tools/call",
        json!({ "name": "list_routes", "arguments": { "module": "orders" } }),
    )
    .await;
    let by_module = tool_text_value(&by_module);
    assert_eq!(by_module["count"], 2);

    let by_method = call(
        &server,
        "tools/call",
        json!({ "name": "list_routes", "arguments": { "method": "get", "path": "/catalog" } }),
    )
    .await;
    assert_eq!(tool_text_value(&by_method)["count"], 1);
}

#[tokio::test]
async fn get_route_by_name_and_by_method_path() {
    let server = server();
    let by_name = call(
        &server,
        "tools/call",
        json!({ "name": "get_route", "arguments": { "name": "orders.index" } }),
    )
    .await;
    let by_name = tool_text_value(&by_name);
    assert_eq!(by_name["route"]["path"], "/orders");
    assert_eq!(by_name["module"]["name"], "orders");

    let by_path = call(
        &server,
        "tools/call",
        json!({ "name": "get_route", "arguments": { "method": "POST", "path": "/orders" } }),
    )
    .await;
    assert_eq!(tool_text_value(&by_path)["route"]["name"], "orders.create");
}

#[tokio::test]
async fn module_graph_is_dependency_first_and_filterable() {
    let server = server();
    let response = call(
        &server,
        "tools/call",
        json!({ "name": "module_graph", "arguments": {} }),
    )
    .await;
    let graph = tool_text_value(&response);
    assert_eq!(graph["topological_order"], json!(["catalog", "orders"]));
    assert_eq!(graph["acyclic"], true);
    assert_eq!(graph["edges"].as_array().expect("edges").len(), 1);

    let filtered = call(
        &server,
        "tools/call",
        json!({ "name": "module_graph", "arguments": { "module": "orders" } }),
    )
    .await;
    let filtered = tool_text_value(&filtered);
    assert_eq!(filtered["nodes"].as_array().expect("nodes").len(), 2);

    let unknown = call(
        &server,
        "tools/call",
        json!({ "name": "module_graph", "arguments": { "module": "missing" } }),
    )
    .await;
    assert_eq!(unknown["error"]["code"], -32602);
}

#[tokio::test]
async fn host_tools_dispatch_and_mark_execution_errors() {
    let server = McpServer::with_host(ProjectSnapshot::new(manifest()), Box::new(StubHost));
    let sql = call(
        &server,
        "tools/call",
        json!({
            "name": "sql_check",
            "arguments": { "path": "sql", "dialect": "postgres", "production": true }
        }),
    )
    .await;
    let sql = tool_text_value(&sql);
    assert_eq!(sql["dialect"], "postgres");
    assert_eq!(sql["production"], true);

    let doctor = call(
        &server,
        "tools/call",
        json!({ "name": "doctor", "arguments": {} }),
    )
    .await;
    assert_eq!(tool_text_value(&doctor)["all_passed"], true);

    let failing = McpServer::with_host(ProjectSnapshot::new(manifest()), Box::new(FailingHost));
    let failed = call(
        &failing,
        "tools/call",
        json!({ "name": "sql_check", "arguments": {} }),
    )
    .await;
    assert_eq!(failed["result"]["isError"], true);
    assert!(
        failed["result"]["content"][0]["text"]
            .as_str()
            .expect("text")
            .contains("sql parser exploded")
    );
}

#[tokio::test]
async fn unknown_method_and_tool_are_rejected() {
    let server = server();
    let method = call(&server, "sampling/createMessage", json!({})).await;
    assert_eq!(method["error"]["code"], -32601);
    assert!(method["error"]["data"]["help"].is_string());

    let tool = call(
        &server,
        "tools/call",
        json!({ "name": "run_task", "arguments": { "name": "deploy" } }),
    )
    .await;
    assert_eq!(tool["error"]["code"], -32602);
}

#[tokio::test]
async fn invalid_params_are_rejected() {
    let server = server();
    for params in [
        json!({}),
        json!({ "name": "list_routes", "arguments": { "method": 5 } }),
        json!({ "name": "list_routes", "arguments": { "unknown": true } }),
        json!({ "name": "get_route", "arguments": {} }),
        json!({ "name": "get_route", "arguments": { "name": "x", "method": "GET" } }),
        json!({ "name": "sql_check", "arguments": {} }),
    ] {
        let response = call(&server, "tools/call", params.clone()).await;
        assert_eq!(
            response["error"]["code"], -32602,
            "expected invalid params for {params}, got {response}"
        );
    }

    let missing_uri = call(&server, "resources/read", json!({})).await;
    assert_eq!(missing_uri["error"]["code"], -32602);

    let bad_initialize = call(&server, "initialize", json!({ "protocolVersion": 5 })).await;
    assert_eq!(bad_initialize["error"]["code"], -32602);
}

#[tokio::test]
async fn malformed_json_rpc_returns_stable_errors() {
    let server = server();

    let parse = server
        .handle_line("this is not json")
        .await
        .expect("response");
    let parse: Value = serde_json::from_str(&parse).expect("JSON");
    assert_eq!(parse["jsonrpc"], "2.0");
    assert_eq!(parse["id"], Value::Null);
    assert_eq!(parse["error"]["code"], -32700);

    let missing_method = server
        .handle_line(r#"{"jsonrpc":"2.0","id":"abc"}"#)
        .await
        .expect("response");
    let missing_method: Value = serde_json::from_str(&missing_method).expect("JSON");
    assert_eq!(missing_method["error"]["code"], -32600);
    assert_eq!(missing_method["id"], "abc");

    let wrong_version = server
        .handle_line(r#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#)
        .await
        .expect("response");
    let wrong_version: Value = serde_json::from_str(&wrong_version).expect("JSON");
    assert_eq!(wrong_version["error"]["code"], -32600);

    assert!(
        server
            .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .await
            .is_none()
    );
    assert!(
        server
            .handle_line(r#"{"jsonrpc":"2.0","method":"nope"}"#)
            .await
            .is_none()
    );
}

#[tokio::test]
async fn batches_mix_calls_and_notifications() {
    let server = server();
    let response = server
        .handle_value(json!([
            { "jsonrpc": "2.0", "id": 1, "method": "ping" },
            { "jsonrpc": "2.0", "method": "notifications/initialized" }
        ]))
        .await
        .expect("batch response");
    let responses = response.as_array().expect("array");
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["result"], json!({}));

    let empty = server
        .handle_value(json!([]))
        .await
        .expect("error response");
    assert_eq!(empty["error"]["code"], -32600);
}

#[tokio::test]
async fn oversized_batches_are_rejected_before_any_request_runs() {
    let server = server();
    let items: Vec<Value> = (0..=super::mcp::MAX_BATCH_SIZE)
        .map(|id| json!({ "jsonrpc": "2.0", "id": id, "method": "ping" }))
        .collect();

    let response = server
        .handle_value(Value::Array(items))
        .await
        .expect("error response");
    assert_eq!(response["error"]["code"], -32600);
    assert!(
        response["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("batch too large")),
        "{response}"
    );

    // Exactly at the limit is still accepted.
    let items: Vec<Value> = (0..super::mcp::MAX_BATCH_SIZE)
        .map(|id| json!({ "jsonrpc": "2.0", "id": id, "method": "ping" }))
        .collect();
    let response = server
        .handle_value(Value::Array(items))
        .await
        .expect("batch response");
    assert_eq!(
        response.as_array().map(Vec::len),
        Some(super::mcp::MAX_BATCH_SIZE)
    );
}
