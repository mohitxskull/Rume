#![no_main]

//! Invariants: DOCTYPE/ENTITY input is rejected, non-`#` reference URIs are
//! rejected before any file resolution, and a parsed assertion always has a
//! non-empty ID. Verification uses one pinned self-signed certificate.

use std::sync::LazyLock;

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use rume_enterprise::saml::{SamlParser, XmlDsigSamlVerifier, parse_iso8601_strict};

const CERT_PEM: &str = r#"-----BEGIN CERTIFICATE-----
MIIDCzCCAfOgAwIBAgIUIQhprMtBy5ReoZF8d+wxMI21IF0wDQYJKoZIhvcNAQEL
BQAwFDESMBAGA1UEAwwJcnVtZS1mdXp6MCAXDTI2MTIwNjA4MDkyNVoYDzIxMjYx
MTEyMDgwOTI1WjAUMRIwEAYDVQQDDAlydW1lLWZ1enowggEiMA0GCSqGSIb3DQEB
AQUAA4IBDwAwggEKAoIBAQDHwERD/fbuoKrD4t2P/CQP6XYqn9S2cJ+YzPQA6NR2
amHid4mpZbdrLLisMZ/bgXypeu4TBVb3S7BvIIFqp5jbPgaDWErFgxN+MOt6NNMc
MSLjhh0xGmlQQ89AXDDVmFDs2jO4d6ZrKpUYJseKfkRTjBsU8GQUKmfrQGaQdby7
65Wh/rlFGkz9XzGoKz7FOOSTf7SxSqetg48SAg5jSsgjrMEme3G1JUOKkZVvkAYx
cVzJRkmMNRagrR/lFet4JrMF6nQawgiV3It3cnOg8oGJQvQD+PBfG8G2zRxj32nj
lsqLefDgHGzjPF6oETqMvfmjHHfyku6+NXMq2m2HVoFZAgMBAAGjUzBRMB0GA1Ud
DgQWBBR3X0e0eNpbCB6Ndr+kwHuSKezpljAfBgNVHSMEGDAWgBR3X0e0eNpbCB6N
dr+kwHuSKezpljAPBgNVHRMBAf8EBTADAQH/MA0GCSqGSIb3DQEBCwUAA4IBAQBN
UoQFKlTpwlA+BIyEtBWDe770KhLtEq4aNCsUA+I9a1rd4qa8Pm3Vb3eE3myomexT
9IyKuKaKW/NPTIO/kCJH6fpu2Q2I5Pfvj0fNGrg0N7Tr/9nVXmVYKg6mCVOoTPFG
KwoRKzx8o3ziT5gGJ2TPUt0rPep39Y16Bl3xF0c9p9xKccnHGxBIBh4F0rl9v1ji
Ghliko88BCe6IV2br32ahUQVAQFphfDXBVpM9sxVbGqHgYGnClwUS6r2Mp7O2gx8
EurRuTGpAMefhudqaK/xuKK4k3VARrzFBFgnBBeC6CN0uouy1QDInZu1fJk8cJ+N
sCgw6TjTUxv5BiDxdYEe
-----END CERTIFICATE-----"#;

static VERIFIER: LazyLock<XmlDsigSamlVerifier> = LazyLock::new(|| {
    XmlDsigSamlVerifier::from_pem_cert(CERT_PEM).expect("static fuzz certificate must parse")
});

/// Returns the value of the first `Reference URI` attribute, if present.
fn reference_uri(input: &str) -> Option<&str> {
    let lower = input.to_ascii_lowercase();
    let mut from = 0;
    while let Some(pos) = lower[from..].find("reference") {
        let start = from + pos;
        let window = &input[start..(start + 512).min(input.len())];
        let lower_window = &lower[start..(start + 512).min(lower.len())];
        if let Some(uri_pos) = lower_window.find("uri=") {
            let rest = &window[uri_pos + 4..];
            let rest = rest.trim_start();
            let quote = rest.chars().next()?;
            if quote == '"' || quote == '\'' {
                return rest[1..].split(quote).next();
            }
        }
        from = start + "reference".len();
    }
    None
}

/// Structure-aware SAML case: the first input byte selects raw vs structured
/// mutation so libFuzzer can explore well-formed envelopes instead of only
/// random bytes.
#[derive(Arbitrary, Debug)]
struct SamlCase {
    assertion_id: String,
    reference: Option<String>,
    transform: bool,
    doctype: bool,
    issuer: String,
    subject: String,
}

fn structured_case(unstructured: &mut arbitrary::Unstructured<'_>) -> Option<String> {
    let case = SamlCase::arbitrary(unstructured).ok()?;
    let id: String = case
        .assertion_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .take(16)
        .collect();
    let id = if id.is_empty() {
        "a".to_string()
    } else {
        format!("_{id}")
    };
    let reference = case
        .reference
        .map(|r| {
            r.chars()
                .filter(|c| !c.is_whitespace() && *c != '"')
                .take(32)
                .collect::<String>()
        })
        .unwrap_or_else(|| format!("#{id}"));
    let doctype = if case.doctype { "<!DOCTYPE x>" } else { "" };
    let transform = if case.transform {
        "<ds:Transforms><ds:Transform Algorithm=\"http://www.w3.org/TR/1999/REC-xslt-19991116\"/></ds:Transforms>"
    } else {
        ""
    };
    Some(format!(
        "{doctype}<saml2:Assertion xmlns:saml2=\"urn:oasis:names:tc:SAML:2.0:assertion\" xmlns:ds=\"http://www.w3.org/2000/09/xmldsig#\" ID=\"{id}\"><saml2:Issuer>{}</saml2:Issuer><saml2:Subject><saml2:NameID>{}</saml2:NameID></saml2:Subject><ds:Signature><ds:SignedInfo><ds:Reference URI=\"{reference}\">{transform}</ds:Reference></ds:SignedInfo></ds:Signature></saml2:Assertion>",
        case.issuer.replace(['<', '>', '&'], ""),
        case.subject.replace(['<', '>', '&'], ""),
    ))
}

fuzz_target!(|data: &[u8]| {
    let structured: Option<String> = if data.first() == Some(&0) {
        structured_case(&mut arbitrary::Unstructured::new(&data[1..]))
    } else {
        None
    };
    let owned;
    let input: &str = if let Some(ref structured) = structured {
        owned = structured.clone();
        &owned
    } else {
        let Ok(input) = std::str::from_utf8(data) else {
            return;
        };
        input
    };
    let lower = input.to_ascii_lowercase();

    if lower.contains("<!doctype") || lower.contains("<!entity") {
        assert!(
            SamlParser::parse_signed(input, &*VERIFIER).is_err(),
            "DOCTYPE/ENTITY must be rejected"
        );
    }

    if let Some(uri) = reference_uri(input)
        && !uri.trim().is_empty()
        && !uri.starts_with('#')
    {
        assert!(
            SamlParser::parse_signed(input, &*VERIFIER).is_err(),
            "non-fragment Reference URI {uri:?} must be rejected"
        );
    }

    if let Ok(assertion) = SamlParser::parse_signed(input, &*VERIFIER) {
        assert!(!assertion.id.is_empty(), "parsed assertion must have an ID");
    }

    let _ = SamlParser::parse_entity_id(input);
    let _ = parse_iso8601_strict(input);
});
