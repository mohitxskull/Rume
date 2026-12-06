//! Islands: server-rendered mount points with typed JSON props.
//!
//! An island is a DOM element the server renders (optionally with fallback
//! markup) and a client module hydrates. The contract is deliberately plain:
//!
//! ```html
//! <div data-island="Counter" data-props="{&quot;start&quot;:0}">…</div>
//! <script type="module" src="/assets/counter.js"></script>
//! ```
//!
//! Props are serialized once and escaped for the attribute context. The
//! browser's dataset API decodes the entities back into JSON. There is no
//! island registry and no hidden global state: assets are an explicit
//! [`IslandAssets`] value passed by the caller.
//!
//! ```
//! use rume_views::{IslandAssets, render_island};
//!
//! let assets = IslandAssets::new().with("Counter", "/assets/counter.js");
//! let markup = render_island("Counter", serde_json::json!({ "start": 0 }), &assets)
//!     .expect("island renders");
//! assert!(markup.as_str().contains("Counter"));
//! ```

use std::collections::BTreeMap;

use serde::Serialize;

use crate::html::{Html, escape_attribute};

/// Maximum island name length.
pub const MAX_ISLAND_NAME_LEN: usize = 128;

/// Client module URLs for islands.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IslandAssets {
    scripts: BTreeMap<String, String>,
}

impl IslandAssets {
    /// Creates an empty asset map.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers the client module for `island`.
    pub fn with(mut self, island: impl Into<String>, module_url: impl Into<String>) -> Self {
        self.scripts.insert(island.into(), module_url.into());
        self
    }

    /// Returns the module URL for `island`.
    pub fn script_for(&self, island: &str) -> Option<&str> {
        self.scripts.get(island).map(String::as_str)
    }

    /// Renders the `<script type="module">` tag for `island`.
    pub fn script_tag(&self, island: &str) -> Result<Html, IslandError> {
        let url = self
            .script_for(island)
            .ok_or_else(|| IslandError::MissingAsset(island.to_string()))?;
        validate_asset_url(url)?;
        Ok(Html::raw(format!(
            "<script type=\"module\" src=\"{}\"></script>",
            escape_attribute(url)
        )))
    }
}

fn validate_asset_url(url: &str) -> Result<(), IslandError> {
    let path_like = url.starts_with('/') || url.starts_with("./") || url.starts_with("../");
    // Why: `//host/x.js` (and `/\host`, which browsers normalize the same way)
    // is protocol-relative and would load the module from an arbitrary origin.
    let protocol_relative = url.starts_with("//") || url.starts_with("/\\");
    let allowed = (path_like && !protocol_relative)
        || url.starts_with("http://")
        || url.starts_with("https://");
    if url.is_empty() || !allowed {
        return Err(IslandError::InvalidAssetUrl(url.to_string()));
    }
    Ok(())
}

/// A server-rendered island mount point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Island {
    name: String,
    props: String,
    markup: Option<Html>,
}

impl Island {
    /// Serializes `props` and creates a mount point for `name`.
    /// Creates an island mount point with serialized props.
    ///
    /// ```
    /// use rume_views::Island;
    ///
    /// let island = Island::new("Counter", serde_json::json!({ "start": 0 }))
    ///     .expect("valid island");
    /// assert_eq!(island.name(), "Counter");
    /// ```
    pub fn new<P: Serialize>(name: impl Into<String>, props: P) -> Result<Self, IslandError> {
        let name = name.into();
        validate_name(&name)?;
        let props =
            serde_json::to_string(&props).map_err(|err| IslandError::Serialize(err.to_string()))?;
        Ok(Self {
            name,
            props,
            markup: None,
        })
    }

    /// Attaches server-rendered fallback markup inside the mount.
    pub fn with_markup(mut self, markup: Html) -> Self {
        self.markup = Some(markup);
        self
    }

    /// Island name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// JSON props before attribute escaping.
    pub fn props(&self) -> &str {
        &self.props
    }

    /// Renders the mount element.
    pub fn render(&self) -> Html {
        let mut out = String::new();
        out.push_str("<div data-island=\"");
        out.push_str(&escape_attribute(&self.name));
        out.push_str("\" data-props=\"");
        out.push_str(&escape_attribute(&self.props));
        out.push_str("\">");
        if let Some(markup) = &self.markup {
            out.push_str(markup.as_str());
        }
        out.push_str("</div>");
        Html::raw(out)
    }
}

/// Renders an island mount plus its client module tag.
pub fn render_island<P: Serialize>(
    name: &str,
    props: P,
    assets: &IslandAssets,
) -> Result<Html, IslandError> {
    let island = Island::new(name, props)?;
    let script = assets.script_tag(name)?;
    Ok(Html::raw(format!(
        "{}{}",
        island.render().as_str(),
        script.as_str()
    )))
}

fn validate_name(name: &str) -> Result<(), IslandError> {
    let valid = !name.is_empty()
        && name.len() <= MAX_ISLAND_NAME_LEN
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'));
    if valid {
        Ok(())
    } else {
        Err(IslandError::InvalidName(name.to_string()))
    }
}

/// Island rendering errors.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IslandError {
    /// The island name is empty, too long, or has invalid characters.
    #[error(
        "invalid island name '{0}': use 1-{MAX_ISLAND_NAME_LEN} ASCII letters, digits, '_', '-', or '.'"
    )]
    InvalidName(String),
    /// Props could not be serialized to JSON.
    #[error("failed to serialize island props: {0}")]
    Serialize(String),
    /// No client module was registered for the island.
    #[error("no client asset registered for island '{0}'")]
    MissingAsset(String),
    /// The asset URL is empty or uses a disallowed scheme.
    #[error("invalid island asset URL '{0}'")]
    InvalidAssetUrl(String),
}

impl IslandError {
    /// Renders the error for logs without exposing prop contents.
    pub fn summary(&self) -> String {
        self.to_string()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn props_are_json_escaped_for_the_attribute_context() {
        let island = Island::new("Counter", json!({ "label": "\"<script>alert(1)</script>" }))
            .expect("island");
        let rendered = island.render();
        let markup = rendered.as_str();

        assert!(markup.contains("data-island=\"Counter\""));
        assert!(markup.contains("&quot;"));
        assert!(!markup.contains("<script>"));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(island.props()).expect("valid JSON"),
            json!({ "label": "\"<script>alert(1)</script>" })
        );
    }

    #[test]
    fn markup_is_rendered_inside_the_mount() {
        let island = Island::new("Counter", json!({ "start": 0 }))
            .expect("island")
            .with_markup(Html::raw("<span>0</span>"));
        let markup = island.render();
        assert!(markup.as_str().contains("><span>0</span></div>"));
    }

    #[test]
    fn names_are_validated() {
        assert!(Island::new("Counter", ()).is_ok());
        assert!(Island::new("admin.counter-2", ()).is_ok());
        for name in [
            "",
            "bad name",
            "bad<name>",
            &"x".repeat(MAX_ISLAND_NAME_LEN + 1),
        ] {
            assert!(matches!(
                Island::new(name, ()),
                Err(IslandError::InvalidName(_))
            ));
        }
    }

    #[test]
    fn asset_urls_are_resolved_and_validated() {
        let assets = IslandAssets::new()
            .with("Counter", "/assets/counter.js")
            .with("Bad", "javascript:alert(1)");

        assert_eq!(assets.script_for("Counter"), Some("/assets/counter.js"));
        assert!(
            assets
                .script_tag("Counter")
                .expect("tag")
                .as_str()
                .contains("src=\"/assets/counter.js\"")
        );
        assert_eq!(
            assets.script_tag("Missing").expect_err("missing"),
            IslandError::MissingAsset("Missing".to_string())
        );
        assert!(matches!(
            assets.script_tag("Bad"),
            Err(IslandError::InvalidAssetUrl(_))
        ));
    }

    #[test]
    fn protocol_relative_asset_urls_are_rejected() {
        for url in ["//evil.example/x.js", "/\\evil.example/x.js"] {
            let assets = IslandAssets::new().with("Counter", url);
            assert!(
                matches!(
                    assets.script_tag("Counter"),
                    Err(IslandError::InvalidAssetUrl(_))
                ),
                "{url} must not load from another origin"
            );
        }

        for url in [
            "/assets/x.js",
            "./x.js",
            "../x.js",
            "https://cdn.example/x.js",
        ] {
            let assets = IslandAssets::new().with("Counter", url);
            assert!(
                assets.script_tag("Counter").is_ok(),
                "{url} must be allowed"
            );
        }
    }

    #[test]
    fn render_island_combines_mount_and_script() {
        let assets = IslandAssets::new().with("Counter", "/assets/counter.js");
        let markup = render_island("Counter", json!({ "start": 0 }), &assets).expect("island");
        let markup = markup.as_str();

        assert!(markup.starts_with("<div data-island=\"Counter\""));
        assert!(markup.ends_with("</script>"));
        assert!(markup.contains("data-props=\"{&quot;start&quot;:0}\""));
        assert!(markup.contains("src=\"/assets/counter.js\""));
    }
}
