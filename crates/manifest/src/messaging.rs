//! Messaging, event, workflow, and channel entries.

use serde::{Deserialize, Serialize};

/// A registered background job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobEntry {
    /// Stable job name.
    pub name: String,
    /// Queue it runs on, when declared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<String>,
}

impl JobEntry {
    /// Creates a job entry.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            queue: None,
        }
    }

    /// Sets the queue name.
    pub fn on_queue(mut self, queue: impl Into<String>) -> Self {
        self.queue = Some(queue.into());
        self
    }
}

/// A domain event type and its subscriber count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventEntry {
    /// Stable event type string.
    pub r#type: String,
    /// Number of registered subscribers.
    pub subscribers: usize,
}

impl EventEntry {
    /// Creates an event entry.
    pub fn new(r#type: impl Into<String>, subscribers: usize) -> Self {
        Self {
            r#type: r#type.into(),
            subscribers,
        }
    }
}

/// A durable workflow and its recorded step names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowEntry {
    /// Stable workflow name.
    pub name: String,
    /// Step names in source order, when known.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<String>,
}

impl WorkflowEntry {
    /// Creates a workflow entry.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            steps: Vec::new(),
        }
    }

    /// Sets the known step names.
    pub fn with_steps<I, S>(mut self, steps: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.steps = steps.into_iter().map(Into::into).collect();
        self
    }
}

/// Channel visibility for realtime subscriptions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelVisibility {
    /// Visibility is not known to the tooling.
    #[default]
    Unknown,
    /// Anyone may subscribe.
    Public,
    /// Subscription requires authorization.
    Private,
    /// Authorized subscription plus member tracking.
    Presence,
}

/// A realtime channel pattern.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelEntry {
    /// Channel pattern (e.g. `orders.{order}`).
    pub name: String,
    /// Visibility class.
    #[serde(default)]
    pub visibility: ChannelVisibility,
}

impl ChannelEntry {
    /// Creates a channel entry.
    pub fn new(name: impl Into<String>, visibility: ChannelVisibility) -> Self {
        Self {
            name: name.into(),
            visibility,
        }
    }
}
