//! Bounded, shared log ring for `rume dev` and its dashboard.
//!
//! Child process stdout/stderr lines are pushed here by the supervisor's log
//! pumps and read by the dashboard. The ring is capped by count so a noisy dev
//! server cannot grow memory without bound.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use serde::Serialize;

/// One captured log line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LogLine {
    /// Role that produced the line (`server`, `worker`, ...).
    pub role: String,
    /// Raw line without its trailing newline.
    pub line: String,
    /// Wall-clock timestamp (UNIX milliseconds).
    pub at_unix_ms: i64,
}

/// Cloneable handle to a bounded log ring.
#[derive(Debug, Clone)]
pub struct LogBuffer {
    inner: Arc<Mutex<VecDeque<LogLine>>>,
    capacity: usize,
}

impl LogBuffer {
    /// Creates a ring retaining at most `capacity` lines.
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            inner: Arc::new(Mutex::new(VecDeque::with_capacity(capacity))),
            capacity,
        }
    }

    /// Appends a line, evicting the oldest beyond capacity.
    pub fn push(&self, role: &str, line: impl Into<String>) {
        let entry = LogLine {
            role: role.to_string(),
            line: line.into(),
            at_unix_ms: rume::now().timestamp_millis(),
        };
        let mut ring = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        ring.push_back(entry);
        while ring.len() > self.capacity {
            ring.pop_front();
        }
    }

    /// Returns up to `limit` lines, newest last.
    pub fn snapshot(&self, limit: usize) -> Vec<LogLine> {
        let ring = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let skip = ring.len().saturating_sub(limit);
        ring.iter().skip(skip).cloned().collect()
    }

    /// Current number of retained lines.
    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_is_bounded_and_keeps_the_newest_lines() {
        let buffer = LogBuffer::new(3);
        for i in 0..6 {
            buffer.push("server", format!("line {i}"));
        }

        assert_eq!(buffer.len(), 3);
        let lines = buffer.snapshot(10);
        assert_eq!(
            lines.iter().map(|l| l.line.as_str()).collect::<Vec<_>>(),
            ["line 3", "line 4", "line 5"]
        );
        assert!(lines.iter().all(|l| l.role == "server"));
    }

    #[test]
    fn snapshot_limit_takes_the_tail() {
        let buffer = LogBuffer::new(10);
        for i in 0..5 {
            buffer.push("worker", format!("{i}"));
        }
        assert_eq!(
            buffer
                .snapshot(2)
                .iter()
                .map(|l| l.line.as_str())
                .collect::<Vec<_>>(),
            ["3", "4"]
        );
    }

    #[test]
    fn clones_share_the_same_ring() {
        let a = LogBuffer::new(4);
        let b = a.clone();
        a.push("relay", "hello");
        assert_eq!(b.len(), 1);
        assert_eq!(b.snapshot(4)[0].line, "hello");
    }
}
