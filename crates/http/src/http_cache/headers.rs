use axum::body::Body;
use axum::http::{HeaderName, Request, header};

/// Request host authority, or a fail-closed marker for ambiguous `Host` headers.
pub(super) enum RequestAuthority {
    Present(String),
    Absent,
    Ambiguous,
}

pub(super) fn extract_request_authority(req: &Request<Body>) -> RequestAuthority {
    let mut hosts = req.headers().get_all(header::HOST).iter();
    let header_host = match (hosts.next(), hosts.next()) {
        (Some(_), Some(_)) => return RequestAuthority::Ambiguous,
        (Some(val), None) => {
            let Ok(s) = val.to_str() else {
                return RequestAuthority::Ambiguous;
            };
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return RequestAuthority::Ambiguous;
            }
            Some(trimmed.to_ascii_lowercase())
        }
        (None, _) => None,
    };
    let uri_authority = req
        .uri()
        .authority()
        .map(|a| a.as_str().to_ascii_lowercase());
    match (header_host, uri_authority) {
        (Some(h), Some(u)) if h != u => RequestAuthority::Ambiguous,
        (Some(h), _) => RequestAuthority::Present(h),
        (None, Some(u)) => RequestAuthority::Present(u),
        (None, None) => RequestAuthority::Absent,
    }
}

/// All values of a header joined strictly, or `InvalidUtf8` if any value is not valid UTF-8.
pub(super) enum StrictHeaderValues {
    Absent,
    Present(String),
    InvalidUtf8,
}

pub(super) fn extract_header_values_strict(
    headers: &axum::http::HeaderMap,
    name: &HeaderName,
) -> StrictHeaderValues {
    let mut joined = String::new();
    let mut found = false;
    for val in headers.get_all(name) {
        let Ok(s) = val.to_str() else {
            return StrictHeaderValues::InvalidUtf8;
        };
        if found {
            joined.push_str(", ");
        }
        joined.push_str(s);
        found = true;
    }
    if found {
        StrictHeaderValues::Present(joined)
    } else {
        StrictHeaderValues::Absent
    }
}

pub(super) fn joined_header_values(
    headers: &axum::http::HeaderMap,
    name: &HeaderName,
) -> Option<String> {
    let mut joined = String::new();
    let mut found = false;
    for val in headers.get_all(name) {
        if let Ok(s) = val.to_str() {
            if found {
                joined.push_str(", ");
            }
            joined.push_str(s);
            found = true;
        }
    }
    found.then_some(joined)
}
