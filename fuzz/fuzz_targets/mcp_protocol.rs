#![no_main]

use libfuzzer_sys::fuzz_target;
use rume_ai::{GetRouteArgs, Id, ListRoutesArgs, Request};

fuzz_target!(|data: &[u8]| {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(data) else {
        return;
    };
    let _ = Request::from_value(&value);
    let _ = Id::from_value(&value);
    if let Some(params) = value.get("params").and_then(|p| p.as_object()) {
        let _ = ListRoutesArgs::parse(params);
        let _ = GetRouteArgs::parse(params);
    }
});
