use super::runtime::{LabelIndex, Runtime};
use super::storage::deserialize_items;
use super::{Graph, IndexMap, ItemStorage};
use crate::edge::Edge;
use crate::node::Node;
use parking_lot::RwLock;
use serde::{Deserialize, Deserializer};
use std::collections::HashMap;
use std::sync::atomic::AtomicU64;

// Match Graph's existing four persisted fields. Derived state is collected as
// each record is decoded, without changing the snapshot format or rescanning
// the loaded storage.
#[derive(Deserialize)]
#[serde(rename = "Graph")]
pub(super) struct LoadedGraph {
    #[serde(deserialize_with = "load_nodes")]
    nodes: LoadedNodes,
    #[serde(deserialize_with = "load_edges")]
    edges: LoadedEdges,
    labels: RwLock<HashMap<String, usize>>,
    indices: RwLock<HashMap<usize, HashMap<String, IndexMap>>>,
}

struct LoadedNodes {
    storage: ItemStorage<Node>,
    labels: LabelIndex,
    clock: u64,
}

struct LoadedEdges {
    storage: ItemStorage<Edge>,
    clock: u64,
}

fn load_nodes<'de, D: Deserializer<'de>>(deserializer: D) -> Result<LoadedNodes, D::Error> {
    let mut labels = LabelIndex::default();
    let mut clock = 0;
    let storage = deserialize_items(deserializer, |_, node: &Node| {
        labels.push(node);
        clock = clock.max(node.created_by).max(node.deleted_by.unwrap_or(0));
    })?;
    Ok(LoadedNodes {
        storage,
        labels,
        clock,
    })
}

fn load_edges<'de, D: Deserializer<'de>>(deserializer: D) -> Result<LoadedEdges, D::Error> {
    let mut clock = 0;
    let storage = deserialize_items(deserializer, |_, edge: &Edge| {
        clock = clock.max(edge.created_by).max(edge.deleted_by.unwrap_or(0));
    })?;
    Ok(LoadedEdges { storage, clock })
}

impl From<LoadedGraph> for Graph {
    fn from(snapshot: LoadedGraph) -> Self {
        Self {
            runtime: Runtime::from_snapshot(snapshot.nodes.labels),
            nodes: snapshot.nodes.storage,
            edges: snapshot.edges.storage,
            labels: snapshot.labels,
            indices: snapshot.indices,
            next_txid: AtomicU64::new(
                snapshot
                    .nodes
                    .clock
                    .max(snapshot.edges.clock)
                    .saturating_add(1),
            ),
            ..Self::new()
        }
    }
}
