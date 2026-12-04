//! Task entries.

use serde::{Deserialize, Serialize};

/// A registered one-off application task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskEntry {
    /// Unique task name.
    pub name: String,
    /// Human-readable description.
    pub description: String,
}

impl TaskEntry {
    /// Creates a task entry.
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
        }
    }
}
