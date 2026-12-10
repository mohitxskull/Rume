//! Resource limits for SAML XML parsing.

use quick_xml::Reader;
use quick_xml::events::Event;

use super::verify::SamlError;

/// Default maximum SAML XML document size (512 KiB).
pub const MAX_SAML_XML_BYTES: usize = 512 * 1024;

/// Hard ceiling for a configurable SAML XML document size (1 MiB).
pub const MAX_SAML_XML_BYTES_CEILING: usize = 1024 * 1024;

/// Maximum XML element nesting depth.
pub const MAX_XML_DEPTH: usize = 64;

/// Maximum attributes on a single XML element.
pub const MAX_ATTRS_PER_ELEMENT: usize = 64;

/// Configurable SAML XML resource limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SamlXmlLimits {
    /// Maximum document size in bytes, clamped to [`MAX_SAML_XML_BYTES_CEILING`].
    pub max_bytes: usize,
    /// Maximum element nesting depth.
    pub max_depth: usize,
    /// Maximum attributes per element.
    pub max_attrs_per_element: usize,
}

impl Default for SamlXmlLimits {
    fn default() -> Self {
        Self {
            max_bytes: MAX_SAML_XML_BYTES,
            max_depth: MAX_XML_DEPTH,
            max_attrs_per_element: MAX_ATTRS_PER_ELEMENT,
        }
    }
}

impl SamlXmlLimits {
    /// Creates limits with `max_bytes`, clamped to the 1 MiB ceiling.
    pub fn with_max_bytes(max_bytes: usize) -> Self {
        Self {
            max_bytes: max_bytes.clamp(1, MAX_SAML_XML_BYTES_CEILING),
            ..Self::default()
        }
    }
}

/// Rejects oversized, too deeply nested, or attribute-heavy XML before any
/// streaming or DOM parse runs.
pub(crate) fn enforce_xml_limits(xml: &str, limits: SamlXmlLimits) -> Result<(), SamlError> {
    if xml.len() > limits.max_bytes {
        return Err(SamlError::Malformed(format!(
            "SAML XML document is {} bytes, exceeding the {} byte limit",
            xml.len(),
            limits.max_bytes
        )));
    }

    let mut reader = Reader::from_str(xml);
    let mut depth = 0usize;
    loop {
        match reader.read_event() {
            Ok(Event::Start(ref e)) => {
                depth += 1;
                check_element(e, depth, limits)?;
            }
            Ok(Event::Empty(ref e)) => {
                check_element(e, depth + 1, limits)?;
            }
            Ok(Event::End(_)) => depth = depth.saturating_sub(1),
            Ok(Event::Eof) => break,
            Err(err) => {
                return Err(SamlError::Malformed(format!("invalid XML document: {err}")));
            }
            _ => {}
        }
    }
    Ok(())
}

fn check_element(
    element: &quick_xml::events::BytesStart<'_>,
    depth: usize,
    limits: SamlXmlLimits,
) -> Result<(), SamlError> {
    if depth > limits.max_depth {
        return Err(SamlError::Malformed(format!(
            "SAML XML nesting depth exceeds {}",
            limits.max_depth
        )));
    }
    if element.attributes().count() > limits.max_attrs_per_element {
        return Err(SamlError::Malformed(format!(
            "SAML XML element has more than {} attributes",
            limits.max_attrs_per_element
        )));
    }
    Ok(())
}
