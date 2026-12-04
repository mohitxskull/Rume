use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

/// A side-effecting tool that a host may implement.
///
/// Mutations are never advertised or dispatched unless the server was
/// explicitly configured to allow them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mutation {
    /// Execute a registered application task.
    RunTask,
}

impl Mutation {
    /// Every mutation this server knows about.
    pub const ALL: &'static [Self] = &[Self::RunTask];

    /// MCP tool name.
    pub fn tool_name(self) -> &'static str {
        match self {
            Self::RunTask => "run_task",
        }
    }

    /// CLI `--allow` flag name.
    pub fn allow_flag(self) -> &'static str {
        match self {
            Self::RunTask => "run-task",
        }
    }

    /// Parses a `--allow` value, accepting `-` or `_` as the separator.
    pub fn from_flag(value: &str) -> Option<Self> {
        let normalized = value.trim().replace('_', "-");
        Self::ALL
            .iter()
            .copied()
            .find(|mutation| mutation.allow_flag() == normalized)
    }
}

/// The set of mutations a server instance may dispatch.
///
/// The default is read-only: no mutating tool is advertised or callable.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MutationPolicy {
    allowed: BTreeSet<Mutation>,
}

impl MutationPolicy {
    /// A policy that allows no mutations.
    pub fn read_only() -> Self {
        Self::default()
    }

    /// Allows one mutation.
    pub fn allow(mut self, mutation: Mutation) -> Self {
        self.allowed.insert(mutation);
        self
    }

    /// Whether `mutation` may be dispatched.
    pub fn allows(&self, mutation: Mutation) -> bool {
        self.allowed.contains(&mutation)
    }

    /// Every allowed mutation, in stable order.
    pub fn allowed(&self) -> impl Iterator<Item = Mutation> + '_ {
        self.allowed.iter().copied()
    }

    /// Builds a policy from repeatable `--allow` values.
    pub fn from_flags<'a, I>(flags: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = &'a str>,
    {
        let mut policy = Self::read_only();
        for flag in flags {
            let mutation = Mutation::from_flag(flag).ok_or_else(|| {
                format!(
                    "unknown --allow value '{flag}' (available: {})",
                    Mutation::ALL
                        .iter()
                        .map(|mutation| mutation.allow_flag())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })?;
            policy.allowed.insert(mutation);
        }
        Ok(policy)
    }
}
