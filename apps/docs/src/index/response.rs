use serde_json::{Value, json};

use super::MAX_RESPONSE_BYTES;

/// Enforces the 30 KB cap by trimming arrays in `keys` order.
fn enforce_cap(value: &mut Value, keys: &[&str]) -> bool {
    let mut truncated = false;
    loop {
        if json_len(value) <= MAX_RESPONSE_BYTES {
            break;
        }
        let mut trimmed = false;
        for key in keys {
            if let Some(array) = value.get_mut(*key).and_then(Value::as_array_mut)
                && array.pop().is_some()
            {
                trimmed = true;
                truncated = true;
                break;
            }
        }
        if !trimmed {
            break;
        }
    }
    truncated
}

pub(crate) fn finish(value: &mut Value, keys: &[&str]) {
    let truncated = enforce_cap(value, keys);
    let current = value
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    value["truncated"] = json!(current || truncated);
}

pub(super) fn array_len(value: &Value, key: &str) -> usize {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|array| array.len())
        .unwrap_or(0)
}

fn json_len(value: &Value) -> usize {
    serde_json::to_string(value)
        .map(|text| text.len())
        .unwrap_or(usize::MAX)
}
