//! HTML entity escaping, tag stripping, and rich-text excerpt generation.

mod escape;
mod excerpt;
mod strip;

pub use escape::{HrefClass, classify_href, escape_html, is_safe_href};
pub use excerpt::excerpt;
pub use strip::strip_html_tags;
