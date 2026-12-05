//! The dependency graph and cycle detection.
//!
//! Nodes are `(provider, project)` pairs, not display names, so two pack entries
//! that point at the same project converge even when their ids differ. Edges are
//! contributed by the selected version of a node and are removed again when that
//! node is re-selected, which is what keeps the fixed-point loop from accumulating
//! stale requirements.

use std::collections::{BTreeMap, BTreeSet};

use pack_core::{
    ArtifactKind, ArtifactSource, DependencyId, DependencyRelation, Side, VersionConstraint,
};

use crate::provider::{ProvidedArtifact, ProviderFile, ProviderId, VersionSummary};

/// Identity of one project inside one provider.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct NodeKey {
    pub provider: ProviderId,
    pub project: String,
}

impl NodeKey {
    pub(crate) fn new(provider: ProviderId, project: impl Into<String>) -> Self {
        Self {
            provider,
            project: project.into(),
        }
    }

    /// Stable label used in reports and requester keys.
    pub(crate) fn label(&self) -> String {
        format!("{}/{}", self.provider, self.project)
    }
}

/// How a node must be resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NodeOrigin {
    /// A catalog project: query versions, then pick one.
    Project,
    /// A fixed source: ask the provider to resolve it directly.
    Source(ArtifactSource),
}

/// Descriptive data that comes from the requester, not the provider.
#[derive(Clone, Debug)]
pub(crate) struct NodeMeta {
    pub display_id: String,
    pub root_id: Option<DependencyId>,
    pub kind: ArtifactKind,
    pub target: String,
    pub side: Side,
    pub required: bool,
    pub origin: NodeOrigin,
    /// Size/hashes the manifest declared for a fixed source.
    pub provided: Option<ProvidedArtifact>,
}

/// One accumulated version requirement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConstraintRecord {
    pub requester: String,
    pub relation: DependencyRelation,
    pub constraint: Option<VersionConstraint>,
    pub version_id: Option<String>,
}

impl ConstraintRecord {
    /// Human rendering used in conflict reports.
    pub(crate) fn describe(&self) -> String {
        let selector = match (&self.version_id, &self.constraint) {
            (Some(version_id), _) => format!("version {version_id}"),
            (None, Some(constraint)) => format!("`{}`", constraint.as_str()),
            (None, None) => "any version".to_owned(),
        };
        format!("{} requires {selector}", self.requester)
    }
}

/// A node in the discovery graph.
#[derive(Clone, Debug)]
pub(crate) struct Node {
    pub meta: NodeMeta,
    pub constraints: BTreeMap<String, ConstraintRecord>,
    pub selected: Option<Selection>,
}

/// One concrete version/file choice.
#[derive(Clone, Debug)]
pub(crate) struct Selection {
    pub version: VersionSummary,
    pub file: ProviderFile,
    pub source: ArtifactSource,
    pub target: String,
    /// Key under which this selection contributes constraints to children.
    pub requester: String,
    pub outgoing: Vec<NodeKey>,
}

impl Selection {
    /// True when two selections name the same version, file and destination.
    pub(crate) fn same_as(&self, other: &Selection) -> bool {
        self.version.version_id == other.version.version_id
            && self.file.file_id == other.file.file_id
            && self.target == other.target
    }
}

/// Build the edge map for cycle detection.
pub(crate) fn edge_map(nodes: &BTreeMap<NodeKey, Node>) -> BTreeMap<NodeKey, BTreeSet<NodeKey>> {
    let mut edges = BTreeMap::new();
    for (key, node) in nodes {
        if let Some(selection) = &node.selected {
            let targets: BTreeSet<_> = selection
                .outgoing
                .iter()
                .filter(|target| nodes.contains_key(*target))
                .cloned()
                .collect();
            edges.insert(key.clone(), targets);
        }
    }
    edges
}

/// Find dependency cycles.
///
/// The graph walk is iterative in spirit but recursive in implementation with a
/// depth guard, because real mod graphs are shallow and this keeps the path easy
/// to read. A cycle is reported once, with its smallest node first so shuffling
/// the provider response cannot change the message.
pub(crate) fn find_cycles(edges: &BTreeMap<NodeKey, BTreeSet<NodeKey>>) -> Vec<Vec<String>> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Color {
        White,
        Gray,
        Black,
    }

    fn visit(
        node: &NodeKey,
        edges: &BTreeMap<NodeKey, BTreeSet<NodeKey>>,
        colors: &mut BTreeMap<NodeKey, Color>,
        stack: &mut Vec<NodeKey>,
        cycles: &mut BTreeSet<Vec<String>>,
        depth: usize,
    ) {
        if depth > 4096 {
            return;
        }
        colors.insert(node.clone(), Color::Gray);
        stack.push(node.clone());
        if let Some(children) = edges.get(node) {
            for child in children {
                match colors.get(child).copied().unwrap_or(Color::White) {
                    Color::White => visit(child, edges, colors, stack, cycles, depth + 1),
                    Color::Gray => {
                        if let Some(position) = stack.iter().position(|item| item == child) {
                            let mut cycle: Vec<String> =
                                stack[position..].iter().map(NodeKey::label).collect();
                            cycle.sort();
                            cycles.insert(cycle);
                        }
                    }
                    Color::Black => {}
                }
            }
        }
        stack.pop();
        colors.insert(node.clone(), Color::Black);
    }

    let mut colors = BTreeMap::new();
    let mut cycles = BTreeSet::new();
    for node in edges.keys() {
        if colors.get(node).copied().unwrap_or(Color::White) == Color::White {
            visit(node, edges, &mut colors, &mut Vec::new(), &mut cycles, 0);
        }
    }
    cycles.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(project: &str) -> NodeKey {
        NodeKey::new(ProviderId::internal("modrinth"), project)
    }

    #[test]
    fn cycles_are_found_and_normalized() {
        let a = key("a");
        let b = key("b");
        let c = key("c");
        let mut edges = BTreeMap::new();
        edges.insert(a.clone(), BTreeSet::from([b.clone()]));
        edges.insert(b.clone(), BTreeSet::from([c.clone()]));
        edges.insert(c.clone(), BTreeSet::from([a.clone()]));
        let cycles = find_cycles(&edges);
        assert_eq!(cycles.len(), 1);
        assert_eq!(cycles[0], ["modrinth/a", "modrinth/b", "modrinth/c"]);
    }

    #[test]
    fn acyclic_graphs_produce_nothing() {
        let a = key("a");
        let b = key("b");
        let mut edges = BTreeMap::new();
        edges.insert(a, BTreeSet::from([b]));
        assert!(find_cycles(&edges).is_empty());
    }

    #[test]
    fn self_cycle_is_found() {
        let a = key("a");
        let mut edges = BTreeMap::new();
        edges.insert(a.clone(), BTreeSet::from([a.clone()]));
        let cycles = find_cycles(&edges);
        assert_eq!(cycles, vec![vec!["modrinth/a".to_owned()]]);
    }
}
