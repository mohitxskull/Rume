//! Pattern-based subscription authorization for private and presence channels.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::sync::Arc;

use rume_messaging::events::BoxFuture;
use serde::{Deserialize, Serialize};

use crate::broadcast::channel::{Channel, ChannelKind};
use crate::broadcast::error::BroadcastError;
use crate::realtime::auth::RealtimeAuth;

/// Caller-provided context passed to channel authorization callbacks.
///
/// The default context carries the authenticated subject and tenant verified by
/// [`RealtimeAuth`]. Applications may use `ChannelRegistry<CustomContext>` with
/// their own context type instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BroadcastAuthContext {
    /// Authenticated subject (user or service account) ID.
    pub subject: String,
    /// Verified tenant ID the channel is interpreted inside.
    pub tenant_id: String,
    /// Optional room restriction from a scoped real-time ticket.
    pub room: Option<String>,
}

impl From<RealtimeAuth> for BroadcastAuthContext {
    fn from(auth: RealtimeAuth) -> Self {
        Self {
            subject: auth.subject,
            tenant_id: auth.tenant_id,
            room: auth.room,
        }
    }
}

/// Presence member returned by a presence-channel authorization callback.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Member {
    /// Stable member identifier (usually the user ID).
    pub id: String,
    /// Minimal member information exposed to other presence subscribers.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub info: serde_json::Value,
}

impl Member {
    /// Creates a presence member.
    pub fn new(id: impl Into<String>, info: serde_json::Value) -> Self {
        Self {
            id: id.into(),
            info,
        }
    }
}

/// Result of a channel authorization callback.
#[derive(Debug, Clone, PartialEq)]
pub enum ChannelAuthorization {
    /// The subscriber may join the channel.
    Allowed,
    /// The subscriber must be rejected.
    Denied,
    /// The subscriber may join a presence channel as `member`.
    Presence(Member),
}

/// Parameters captured by a channel pattern, e.g. `order = "42"` for `orders.{order}`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelParams {
    values: BTreeMap<String, String>,
}

impl ChannelParams {
    /// Returns the captured value for `name`.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    /// Iterates over `(parameter, value)` pairs in name order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.values
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }

    /// Number of captured parameters.
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Whether no parameters were captured.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

type Authorizer<Ctx> =
    dyn Fn(ChannelParams, Ctx) -> BoxFuture<'static, ChannelAuthorization> + Send + Sync;

#[derive(Debug, Clone, PartialEq, Eq)]
enum PatternSegment {
    Literal(String),
    Param(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ChannelPattern {
    segments: Vec<PatternSegment>,
}

impl ChannelPattern {
    fn parse(pattern: &str, kind: ChannelKind) -> Result<Self, BroadcastError> {
        // Why: patterns are channel base names with placeholders, so the shared
        // channel validation (length, ':', control characters) applies first.
        let probe = match kind {
            ChannelKind::Public => Channel::Public(pattern.to_string()),
            ChannelKind::Private => Channel::Private(pattern.to_string()),
            ChannelKind::Presence => Channel::Presence(pattern.to_string()),
        };
        probe.validate()?;

        let mut segments = Vec::new();
        let mut seen = BTreeMap::new();
        for raw in pattern.split('.') {
            if raw.is_empty() {
                return Err(BroadcastError::InvalidPattern {
                    reason: "pattern segments must not be empty",
                });
            }
            let segment = if raw.starts_with('{') || raw.ends_with('}') {
                let Some(name) = raw.strip_prefix('{').and_then(|s| s.strip_suffix('}')) else {
                    return Err(BroadcastError::InvalidPattern {
                        reason: "placeholders must be written as `{name}`",
                    });
                };
                if !is_valid_param_name(name) {
                    return Err(BroadcastError::InvalidPattern {
                        reason: "placeholder names must start with a letter or '_' and contain only letters, digits, and '_'",
                    });
                }
                if seen.insert(name.to_string(), ()).is_some() {
                    return Err(BroadcastError::InvalidPattern {
                        reason: "placeholder names must be unique within a pattern",
                    });
                }
                PatternSegment::Param(name.to_string())
            } else {
                if raw.contains('{') || raw.contains('}') {
                    return Err(BroadcastError::InvalidPattern {
                        reason: "placeholders must be written as `{name}`",
                    });
                }
                PatternSegment::Literal(raw.to_string())
            };
            segments.push(segment);
        }

        Ok(Self { segments })
    }

    fn matches(&self, name: &str) -> Option<ChannelParams> {
        let mut parts = name.split('.');
        let mut values = BTreeMap::new();
        for segment in &self.segments {
            let part = parts.next()?;
            match segment {
                PatternSegment::Literal(literal) => {
                    if literal != part {
                        return None;
                    }
                }
                PatternSegment::Param(param) => {
                    // Why: placeholders match exactly one non-empty segment, so
                    // `orders.{order}` never captures `42.eu`.
                    if part.is_empty() {
                        return None;
                    }
                    values.insert(param.clone(), part.to_string());
                }
            }
        }
        if parts.next().is_some() {
            return None;
        }
        Some(ChannelParams { values })
    }
}

fn is_valid_param_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

struct RegistryEntry<Ctx> {
    pattern: ChannelPattern,
    authorize: Arc<Authorizer<Ctx>>,
}

impl<Ctx> Clone for RegistryEntry<Ctx> {
    fn clone(&self) -> Self {
        Self {
            pattern: self.pattern.clone(),
            authorize: Arc::clone(&self.authorize),
        }
    }
}

impl<Ctx> fmt::Debug for RegistryEntry<Ctx> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegistryEntry")
            .field("pattern", &self.pattern)
            .finish_non_exhaustive()
    }
}

impl<Ctx> RegistryEntry<Ctx>
where
    Ctx: Send + 'static,
{
    fn new<F, Fut>(pattern: ChannelPattern, authorize: F) -> Self
    where
        F: Fn(ChannelParams, Ctx) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ChannelAuthorization> + Send + 'static,
    {
        Self {
            pattern,
            authorize: Arc::new(move |params, context| Box::pin(authorize(params, context))),
        }
    }
}

/// Registry mapping private/presence channel patterns to async authorization callbacks.
///
/// Patterns use `{name}` placeholders that match exactly one dot-separated
/// segment, e.g. `orders.{order}` matches `orders.42` with `order = "42"`.
/// Registration order is matching order: the first matching pattern wins.
///
/// Public channels are always allowed and never consult the registry.
/// Unregistered private or presence channels are denied.
pub struct ChannelRegistry<Ctx = BroadcastAuthContext> {
    private: Vec<RegistryEntry<Ctx>>,
    presence: Vec<RegistryEntry<Ctx>>,
    /// First malformed pattern registered through an infallible convenience
    /// constructor. Authorization fails closed with this error instead of
    /// panicking during registration.
    registration_error: Option<BroadcastError>,
}

impl<Ctx> Clone for ChannelRegistry<Ctx> {
    fn clone(&self) -> Self {
        Self {
            private: self.private.clone(),
            presence: self.presence.clone(),
            registration_error: self.registration_error,
        }
    }
}

impl<Ctx> Default for ChannelRegistry<Ctx> {
    fn default() -> Self {
        Self {
            private: Vec::new(),
            presence: Vec::new(),
            registration_error: None,
        }
    }
}

impl<Ctx> fmt::Debug for ChannelRegistry<Ctx> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChannelRegistry")
            .field(
                "private",
                &self
                    .private
                    .iter()
                    .map(|entry| &entry.pattern)
                    .collect::<Vec<_>>(),
            )
            .field(
                "presence",
                &self
                    .presence
                    .iter()
                    .map(|entry| &entry.pattern)
                    .collect::<Vec<_>>(),
            )
            .field("registration_error", &self.registration_error)
            .finish()
    }
}

impl<Ctx> ChannelRegistry<Ctx>
where
    Ctx: Send + 'static,
{
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    fn record_registration_error(&mut self, err: BroadcastError) {
        if self.registration_error.is_none() {
            self.registration_error = Some(err);
        }
    }

    /// Registers a private-channel pattern without panicking.
    ///
    /// A malformed pattern is recorded on the registry and surfaced as an
    /// error from [`Self::authorize`] for private/presence channels (fail
    /// closed). Use [`Self::try_private`] to receive the error immediately.
    pub fn private<F, Fut>(mut self, pattern: impl Into<String>, authorize: F) -> Self
    where
        F: Fn(ChannelParams, Ctx) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ChannelAuthorization> + Send + 'static,
    {
        match ChannelPattern::parse(&pattern.into(), ChannelKind::Private) {
            Ok(pattern) => self.private.push(RegistryEntry::new(pattern, authorize)),
            Err(err) => self.record_registration_error(err),
        }
        self
    }

    /// Fallible variant of [`Self::private`].
    pub fn try_private<F, Fut>(
        mut self,
        pattern: impl Into<String>,
        authorize: F,
    ) -> Result<Self, BroadcastError>
    where
        F: Fn(ChannelParams, Ctx) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ChannelAuthorization> + Send + 'static,
    {
        let pattern = ChannelPattern::parse(&pattern.into(), ChannelKind::Private)?;
        self.private.push(RegistryEntry::new(pattern, authorize));
        Ok(self)
    }

    /// Registers a presence-channel pattern without panicking.
    ///
    /// A malformed pattern is recorded on the registry and surfaced as an
    /// error from [`Self::authorize`] for private/presence channels (fail
    /// closed). Use [`Self::try_presence`] to receive the error immediately.
    pub fn presence<F, Fut>(mut self, pattern: impl Into<String>, authorize: F) -> Self
    where
        F: Fn(ChannelParams, Ctx) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ChannelAuthorization> + Send + 'static,
    {
        match ChannelPattern::parse(&pattern.into(), ChannelKind::Presence) {
            Ok(pattern) => self.presence.push(RegistryEntry::new(pattern, authorize)),
            Err(err) => self.record_registration_error(err),
        }
        self
    }

    /// Fallible variant of [`Self::presence`].
    pub fn try_presence<F, Fut>(
        mut self,
        pattern: impl Into<String>,
        authorize: F,
    ) -> Result<Self, BroadcastError>
    where
        F: Fn(ChannelParams, Ctx) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ChannelAuthorization> + Send + 'static,
    {
        let pattern = ChannelPattern::parse(&pattern.into(), ChannelKind::Presence)?;
        self.presence.push(RegistryEntry::new(pattern, authorize));
        Ok(self)
    }

    /// Authorizes `channel` with `context`.
    ///
    /// Public channels return [`ChannelAuthorization::Allowed`]. Private and
    /// presence channels first surface any malformed pattern recorded by the
    /// infallible [`Self::private`]/[`Self::presence`] constructors (fail
    /// closed), then run the first matching registered callback; channels with
    /// no matching pattern return [`ChannelAuthorization::Denied`].
    pub async fn authorize(
        &self,
        channel: &Channel,
        context: Ctx,
    ) -> Result<ChannelAuthorization, BroadcastError> {
        channel.validate()?;
        let entries = match channel.kind() {
            ChannelKind::Public => return Ok(ChannelAuthorization::Allowed),
            ChannelKind::Private => &self.private,
            ChannelKind::Presence => &self.presence,
        };
        if let Some(err) = self.registration_error {
            return Err(err);
        }

        let Some((entry, params)) = entries.iter().find_map(|entry| {
            entry
                .pattern
                .matches(channel.name())
                .map(|params| (entry, params))
        }) else {
            return Ok(ChannelAuthorization::Denied);
        };

        Ok((entry.authorize)(params, context).await)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn context(subject: &str, tenant: &str) -> BroadcastAuthContext {
        BroadcastAuthContext {
            subject: subject.to_string(),
            tenant_id: tenant.to_string(),
            room: None,
        }
    }

    #[tokio::test]
    async fn private_pattern_captures_params_and_receives_context() {
        let registry: ChannelRegistry<BroadcastAuthContext> = ChannelRegistry::new().private(
            "orders.{order}",
            |params, ctx: BroadcastAuthContext| async move {
                if params.get("order") == Some("42")
                    && ctx.subject == "user-1"
                    && ctx.tenant_id == "acme"
                {
                    ChannelAuthorization::Allowed
                } else {
                    ChannelAuthorization::Denied
                }
            },
        );

        assert_eq!(
            registry
                .authorize(&Channel::private("orders.42"), context("user-1", "acme"))
                .await
                .expect("authorize"),
            ChannelAuthorization::Allowed
        );
        assert_eq!(
            registry
                .authorize(&Channel::private("orders.7"), context("user-1", "acme"))
                .await
                .expect("authorize"),
            ChannelAuthorization::Denied
        );
    }

    #[tokio::test]
    async fn presence_pattern_returns_member() {
        let registry: ChannelRegistry<BroadcastAuthContext> = ChannelRegistry::new().presence(
            "teams.{team}",
            |params, ctx: BroadcastAuthContext| async move {
                if params.get("team") == Some("7") {
                    ChannelAuthorization::Presence(Member::new(ctx.subject, json!({ "team": 7 })))
                } else {
                    ChannelAuthorization::Denied
                }
            },
        );

        assert_eq!(
            registry
                .authorize(&Channel::presence("teams.7"), context("user-1", "acme"))
                .await
                .expect("authorize"),
            ChannelAuthorization::Presence(Member::new("user-1", json!({ "team": 7 })))
        );
    }

    #[tokio::test]
    async fn unregistered_private_and_presence_are_denied_but_public_is_allowed() {
        let registry: ChannelRegistry<BroadcastAuthContext> = ChannelRegistry::new();

        assert_eq!(
            registry
                .authorize(&Channel::private("orders.42"), context("user-1", "acme"))
                .await
                .expect("authorize"),
            ChannelAuthorization::Denied
        );
        assert_eq!(
            registry
                .authorize(&Channel::presence("teams.7"), context("user-1", "acme"))
                .await
                .expect("authorize"),
            ChannelAuthorization::Denied
        );
        assert_eq!(
            registry
                .authorize(&Channel::public("lobby"), context("user-1", "acme"))
                .await
                .expect("authorize"),
            ChannelAuthorization::Allowed
        );
    }

    #[tokio::test]
    async fn patterns_are_kind_scoped_and_match_whole_segments() {
        let registry: ChannelRegistry<BroadcastAuthContext> = ChannelRegistry::new()
            .private("teams.{team}", |_, _| async {
                ChannelAuthorization::Allowed
            })
            .private("orders.{order}", |_, _| async {
                ChannelAuthorization::Allowed
            });

        assert_eq!(
            registry
                .authorize(&Channel::presence("teams.7"), context("u", "acme"))
                .await
                .expect("authorize"),
            ChannelAuthorization::Denied,
            "a private pattern must not authorize a presence channel"
        );
        assert_eq!(
            registry
                .authorize(&Channel::private("orders.42.eu"), context("u", "acme"))
                .await
                .expect("authorize"),
            ChannelAuthorization::Denied,
            "placeholders match exactly one segment"
        );
    }

    #[tokio::test]
    async fn invalid_channel_names_are_rejected() {
        let registry: ChannelRegistry<BroadcastAuthContext> = ChannelRegistry::new();
        assert!(matches!(
            registry
                .authorize(&Channel::private("bad:name"), context("u", "acme"))
                .await,
            Err(BroadcastError::InvalidChannel { .. })
        ));
    }

    #[test]
    fn malformed_patterns_are_rejected() {
        for pattern in [
            "",
            "orders..{order}",
            "orders.{order",
            "orders.{}",
            "orders.{1order}",
            "orders.{order}.items.{order}",
        ] {
            let result: Result<ChannelRegistry<()>, _> = ChannelRegistry::new()
                .try_private(pattern, |_, _| async { ChannelAuthorization::Allowed });
            assert!(
                matches!(
                    result,
                    Err(BroadcastError::InvalidPattern { .. })
                        | Err(BroadcastError::InvalidChannel { .. })
                ),
                "pattern {pattern:?} should be rejected, got {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn malformed_private_pattern_fails_closed_without_panicking() {
        let registry: ChannelRegistry<()> = ChannelRegistry::new()
            .private("orders.{order", |_, _| async {
                ChannelAuthorization::Allowed
            });
        let result = registry.authorize(&Channel::private("orders.1"), ()).await;
        assert!(matches!(result, Err(BroadcastError::InvalidPattern { .. })));
    }
}
