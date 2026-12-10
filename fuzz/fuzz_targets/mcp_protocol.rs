#![no_main]

//! Invariants: every accepted request is a JSON-RPC 2.0 envelope, every
//! constructed response serializes with `"jsonrpc":"2.0"`, and batch arrays
//! are never accepted as a single request.

use libfuzzer_sys::fuzz_target;
use rume_ai::{GetRouteArgs, Id, ListRoutesArgs, Request, Response};

fuzz_target!(|data: &[u8]| {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(data) else {
        return;
    };

    if value.is_array() {
        assert!(
            Request::from_value(&value).is_err(),
            "a batch is not a single request"
        );
    }

    if let Ok(request) = Request::from_value(&value) {
        assert!(!request.method.is_empty());
        let id = request.id.clone().unwrap_or(Id::Null);
        let response = Response::success(id, serde_json::json!({}));
        assert_eq!(response.into_value()["jsonrpc"], "2.0");
    }

    let _ = Id::from_value(&value);
    if let Some(params) = value.get("params").and_then(|p| p.as_object()) {
        let _ = ListRoutesArgs::parse(params);
        let _ = GetRouteArgs::parse(params);
    }
});
