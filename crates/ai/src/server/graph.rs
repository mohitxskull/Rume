use std::collections::{BTreeMap, BTreeSet};

use rume_manifest::Manifest;
use serde::{Deserialize, Serialize};

use crate::error::McpError;

/// One module node in the dependency graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleNode {
    /// Module name.
    pub name: String,
    /// Direct dependencies.
    pub dependencies: Vec<String>,
    /// Route names owned by the module.
    pub routes: Vec<String>,
}

/// One dependency edge (`module` depends on `depends_on`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleEdge {
    /// Dependent module.
    pub module: String,
    /// Module it depends on.
    pub depends_on: String,
}

/// The module DAG with dependency-first topological order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleGraph {
    /// Included modules, sorted by name.
    pub nodes: Vec<ModuleNode>,
    /// Dependency edges between included modules.
    pub edges: Vec<ModuleEdge>,
    /// Dependencies before dependents.
    pub topological_order: Vec<String>,
    /// Whether every included module appears in the topological order.
    pub acyclic: bool,
    /// Modules left out of the order because they participate in a cycle.
    pub unresolved: Vec<String>,
}

impl ModuleGraph {
    /// Builds the graph, optionally restricted to `filter` and its transitive
    /// dependencies.
    pub fn from_manifest(manifest: &Manifest, filter: Option<&str>) -> Result<Self, McpError> {
        let by_name: BTreeMap<&str, _> = manifest
            .modules
            .iter()
            .map(|module| (module.name.as_str(), module))
            .collect();

        let included: BTreeSet<String> = match filter {
            Some(name) => {
                if !by_name.contains_key(name) {
                    return Err(McpError::InvalidParams(format!("unknown module '{name}'")));
                }
                let mut included = BTreeSet::new();
                let mut stack = vec![name.to_string()];
                while let Some(current) = stack.pop() {
                    if !included.insert(current.clone()) {
                        continue;
                    }
                    if let Some(module) = by_name.get(current.as_str()) {
                        stack.extend(module.dependencies.iter().cloned());
                    }
                }
                included
            }
            None => manifest
                .modules
                .iter()
                .map(|module| module.name.clone())
                .collect(),
        };

        let nodes: Vec<ModuleNode> = manifest
            .modules
            .iter()
            .filter(|module| included.contains(&module.name))
            .map(|module| ModuleNode {
                name: module.name.clone(),
                dependencies: module
                    .dependencies
                    .iter()
                    .filter(|dependency| included.contains(*dependency))
                    .cloned()
                    .collect(),
                routes: module.routes.clone(),
            })
            .collect();

        let edges: Vec<ModuleEdge> = nodes
            .iter()
            .flat_map(|node| {
                node.dependencies.iter().map(|dependency| ModuleEdge {
                    module: node.name.clone(),
                    depends_on: dependency.clone(),
                })
            })
            .collect();

        let mut indegree: BTreeMap<&str, usize> = nodes
            .iter()
            .map(|node| (node.name.as_str(), node.dependencies.len()))
            .collect();
        let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for node in &nodes {
            for dependency in &node.dependencies {
                dependents
                    .entry(dependency.as_str())
                    .or_default()
                    .push(node.name.as_str());
            }
        }

        let mut ready: BTreeSet<&str> = indegree
            .iter()
            .filter(|(_, degree)| **degree == 0)
            .map(|(name, _)| *name)
            .collect();
        let mut topological_order = Vec::with_capacity(nodes.len());
        while let Some(name) = ready.pop_first() {
            topological_order.push(name.to_string());
            for dependent in dependents.get(name).into_iter().flatten() {
                if let Some(degree) = indegree.get_mut(dependent) {
                    *degree -= 1;
                    if *degree == 0 {
                        ready.insert(dependent);
                    }
                }
            }
        }

        let ordered: BTreeSet<&str> = topological_order.iter().map(String::as_str).collect();
        let unresolved: Vec<String> = nodes
            .iter()
            .map(|node| node.name.clone())
            .filter(|name| !ordered.contains(name.as_str()))
            .collect();

        Ok(Self {
            acyclic: unresolved.is_empty(),
            nodes,
            edges,
            topological_order,
            unresolved,
        })
    }
}
