//! Channel model and centralized channel-name validation.

use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::broadcast::error::BroadcastError;

/// Maximum length in bytes of a channel wire name (including its kind prefix).
pub const MAX_CHANNEL_WIRE_NAME_LEN: usize = 200;

/// Kind of a real-time channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelKind {
    /// Open channel that does not require authorization.
    Public,
    /// Channel that requires an authorization callback to return
    /// [`Allowed`](crate::broadcast::ChannelAuthorization::Allowed).
    Private,
    /// Channel that requires an authorization callback to return
    /// [`Presence`](crate::broadcast::ChannelAuthorization::Presence) with the
    /// joining member.
    Presence,
}

impl ChannelKind {
    /// Prefix prepended to the channel name on the wire.
    pub const fn wire_prefix(self) -> &'static str {
        match self {
            Self::Public => "",
            Self::Private => "private-",
            Self::Presence => "presence-",
        }
    }
}

impl fmt::Display for ChannelKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Public => "public",
            Self::Private => "private",
            Self::Presence => "presence",
        })
    }
}

/// Reason a channel name failed validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ChannelNameError {
    /// The channel name is empty.
    #[error("channel name must not be empty")]
    Empty,
    /// The channel wire name is longer than [`MAX_CHANNEL_WIRE_NAME_LEN`].
    #[error("channel name exceeds the maximum length of {max} bytes")]
    TooLong {
        /// Maximum allowed wire-name length.
        max: usize,
    },
    /// The channel name contains `:`, which the hub reserves as its room-key separator.
    #[error("channel name must not contain the reserved ':' separator")]
    ReservedSeparator,
    /// The channel name contains control characters.
    #[error("channel name must not contain control characters")]
    ControlCharacter,
    /// A public channel name starts with a prefix reserved for private/presence channels.
    #[error(
        "public channel names must not start with the reserved 'private-' or 'presence-' prefix"
    )]
    ReservedPrefix,
}

/// A real-time channel addressed by a broadcast.
///
/// The tenant is deliberately **not** part of the channel string: the
/// [`RealtimeHub`](crate::realtime::RealtimeHub) scopes every room by
/// `(tenant_id, room)`, so a channel name is always interpreted inside the
/// authenticated tenant.
///
/// Constructors are infallible for ergonomics; call [`Channel::validate`]
/// (or use [`Channel::parse_wire_name`]) before delivering to reject invalid
/// names with a typed [`BroadcastError`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Channel {
    /// Open channel, e.g. `orders.42`.
    Public(String),
    /// Authorized channel, e.g. `private-orders.42`.
    Private(String),
    /// Authorized channel with member presence, e.g. `presence-teams.7`.
    Presence(String),
}

impl Channel {
    /// Creates a public channel.
    pub fn public(name: impl Into<String>) -> Self {
        Self::Public(name.into())
    }

    /// Creates a private channel.
    pub fn private(name: impl Into<String>) -> Self {
        Self::Private(name.into())
    }

    /// Creates a presence channel.
    pub fn presence(name: impl Into<String>) -> Self {
        Self::Presence(name.into())
    }

    /// Returns the kind of this channel.
    pub fn kind(&self) -> ChannelKind {
        match self {
            Self::Public(_) => ChannelKind::Public,
            Self::Private(_) => ChannelKind::Private,
            Self::Presence(_) => ChannelKind::Presence,
        }
    }

    /// Returns the channel name without its kind prefix.
    pub fn name(&self) -> &str {
        match self {
            Self::Public(name) | Self::Private(name) | Self::Presence(name) => name,
        }
    }

    /// Returns the full wire name, e.g. `private-orders.42`.
    pub fn wire_name(&self) -> String {
        let mut wire = String::with_capacity(self.kind().wire_prefix().len() + self.name().len());
        wire.push_str(self.kind().wire_prefix());
        wire.push_str(self.name());
        wire
    }

    /// Validates this channel's wire name.
    ///
    /// Rules are centralized here: non-empty, at most
    /// [`MAX_CHANNEL_WIRE_NAME_LEN`] bytes, no `:` (the hub's room-key
    /// separator), no control characters, and public names may not use the
    /// reserved `private-` / `presence-` prefixes.
    pub fn validate(&self) -> Result<(), BroadcastError> {
        let kind = self.kind();
        let name = self.name();

        let reason = if name.is_empty() {
            Some(ChannelNameError::Empty)
        } else if kind.wire_prefix().len() + name.len() > MAX_CHANNEL_WIRE_NAME_LEN {
            Some(ChannelNameError::TooLong {
                max: MAX_CHANNEL_WIRE_NAME_LEN,
            })
        } else if name.contains(':') {
            Some(ChannelNameError::ReservedSeparator)
        } else if name.chars().any(char::is_control) {
            Some(ChannelNameError::ControlCharacter)
        } else if matches!(self, Self::Public(_))
            && (name.starts_with("private-") || name.starts_with("presence-"))
        {
            Some(ChannelNameError::ReservedPrefix)
        } else {
            None
        };

        match reason {
            Some(reason) => Err(BroadcastError::InvalidChannel { kind, reason }),
            None => Ok(()),
        }
    }

    /// Parses and validates a wire name such as `private-orders.42`.
    ///
    /// Names without a reserved prefix are treated as public channels.
    pub fn parse_wire_name(wire: &str) -> Result<Self, BroadcastError> {
        let channel = if let Some(rest) = wire.strip_prefix(ChannelKind::Private.wire_prefix()) {
            Self::Private(rest.to_string())
        } else if let Some(rest) = wire.strip_prefix(ChannelKind::Presence.wire_prefix()) {
            Self::Presence(rest.to_string())
        } else {
            Self::Public(wire.to_string())
        };
        channel.validate()?;
        Ok(channel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_name_includes_kind_prefix() {
        assert_eq!(Channel::public("orders.42").wire_name(), "orders.42");
        assert_eq!(
            Channel::private("orders.42").wire_name(),
            "private-orders.42"
        );
        assert_eq!(Channel::presence("teams.7").wire_name(), "presence-teams.7");
    }

    #[test]
    fn parse_wire_name_round_trips_every_kind() {
        for channel in [
            Channel::public("orders.42"),
            Channel::private("orders.42"),
            Channel::presence("teams.7"),
        ] {
            let parsed = Channel::parse_wire_name(&channel.wire_name()).expect("valid wire name");
            assert_eq!(parsed, channel);
        }
    }

    #[test]
    fn validate_rejects_empty_colon_control_and_oversized_names() {
        assert_eq!(
            Channel::private("").validate(),
            Err(BroadcastError::InvalidChannel {
                kind: ChannelKind::Private,
                reason: ChannelNameError::Empty,
            })
        );
        assert_eq!(
            Channel::public("a:b").validate(),
            Err(BroadcastError::InvalidChannel {
                kind: ChannelKind::Public,
                reason: ChannelNameError::ReservedSeparator,
            })
        );
        assert_eq!(
            Channel::presence("a\nb").validate(),
            Err(BroadcastError::InvalidChannel {
                kind: ChannelKind::Presence,
                reason: ChannelNameError::ControlCharacter,
            })
        );
        let too_long = "x".repeat(MAX_CHANNEL_WIRE_NAME_LEN);
        assert_eq!(
            Channel::private(too_long).validate(),
            Err(BroadcastError::InvalidChannel {
                kind: ChannelKind::Private,
                reason: ChannelNameError::TooLong {
                    max: MAX_CHANNEL_WIRE_NAME_LEN,
                },
            })
        );
    }

    #[test]
    fn validate_rejects_public_names_with_reserved_prefixes() {
        for name in ["private-orders.42", "presence-teams.7"] {
            assert_eq!(
                Channel::public(name).validate(),
                Err(BroadcastError::InvalidChannel {
                    kind: ChannelKind::Public,
                    reason: ChannelNameError::ReservedPrefix,
                })
            );
        }
    }

    #[test]
    fn parse_wire_name_rejects_prefix_without_name() {
        assert_eq!(
            Channel::parse_wire_name("private-"),
            Err(BroadcastError::InvalidChannel {
                kind: ChannelKind::Private,
                reason: ChannelNameError::Empty,
            })
        );
    }
}
