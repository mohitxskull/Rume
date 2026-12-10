#![no_main]

//! Invariants: deserializers never panic, filter limits reject oversized
//! input, and ETag matching is reflexive only for a matching value.

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use rume_enterprise::enterprise::scim::store::if_match_satisfies;
use rume_enterprise::enterprise::scim::{
    ScimErrorResponse, ScimFilter, ScimGroup, ScimListResponse, ScimPatchRequest, ScimUser,
};

/// Structure-aware SCIM case: the first input byte selects raw vs structured
/// mutation so filters and patch bodies are generated with valid shapes.
#[derive(Arbitrary, Debug)]
struct ScimCase {
    attribute: String,
    value: String,
    operator: u8,
    nested: bool,
}

fn structured_json(unstructured: &mut arbitrary::Unstructured<'_>) -> Option<Vec<u8>> {
    let case = ScimCase::arbitrary(unstructured).ok()?;
    let attribute: String = case
        .attribute
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(16)
        .collect();
    let attribute = if attribute.is_empty() {
        "userName".to_string()
    } else {
        attribute
    };
    let value: String = case
        .value
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '@' || *c == '.')
        .take(24)
        .collect();
    let op = match case.operator % 6 {
        0 => "eq",
        1 => "ne",
        2 => "co",
        3 => "sw",
        4 => "ew",
        _ => "pr",
    };
    let filter = if op == "pr" {
        format!("{attribute} pr")
    } else if case.nested {
        format!("({attribute} {op} \"{value}\") and (active eq true)")
    } else {
        format!("{attribute} {op} \"{value}\"")
    };
    Some(filter.into_bytes())
}

fuzz_target!(|data: &[u8]| {
    let structured: Option<Vec<u8>> = if data.first() == Some(&0) {
        structured_json(&mut arbitrary::Unstructured::new(&data[1..]))
    } else {
        None
    };
    let data: &[u8] = structured.as_deref().unwrap_or(data);
    let _ = serde_json::from_slice::<ScimUser>(data);
    let _ = serde_json::from_slice::<ScimGroup>(data);
    let _ = serde_json::from_slice::<ScimListResponse<ScimUser>>(data);
    let _ = serde_json::from_slice::<ScimErrorResponse>(data);
    let _ = serde_json::from_slice::<ScimPatchRequest>(data);

    if let Ok(filter_str) = std::str::from_utf8(data) {
        let _ = ScimFilter::parse(filter_str);
        assert!(
            ScimFilter::parse_with_limits(filter_str, 64, 2).is_err() || filter_str.len() <= 64,
            "length limit must reject oversized filters"
        );
        if let Ok(filter) = ScimFilter::parse(filter_str)
            && let Ok(user) = serde_json::from_str::<ScimUser>("{}")
            && let Ok(group) = serde_json::from_str::<ScimGroup>("{}")
        {
            let _ = filter.matches_user(&user);
            let _ = filter.matches_group(&group);
        }
    }

    assert!(if_match_satisfies("*", None));
    assert!(if_match_satisfies("\"tag\"", Some("\"tag\"")));
    assert!(!if_match_satisfies("\"tag\"", Some("\"other\"")));
});
